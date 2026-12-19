//! Forwarding ports of pods, Services and workloads to this computer: the dialog that starts a
//! forward, and the list of those running that opens from the title bar.

use std::{cell::RefCell, rc::Rc};

use editor::{Assist, Completion, Editor, EditorEvent, Hover};
use gpui::{
    App, AppContext as _, ClipboardItem, Context, DismissEvent, Entity, EventEmitter, FocusHandle,
    Focusable, IntoElement, ParentElement, Pixels, Point, Render, SharedString, Styled, Task,
    Window, div, prelude::*, px,
};
use serde_json::Value;
use services_api::{
    ForwardProtocol, KindId, ObjectRef, PortForward, PortForwardSpec, Request, Response, Tone,
};

use crate::{
    assets::IconName,
    components::{Button, IconButton, banner, popover, tag},
    overlays,
    picker::score,
    shell,
    stores::{
        AppState,
        resources::{ListKey, ResourceList},
    },
    theme,
};

/// The kinds whose ports can be forwarded: pods, and what sends traffic to pods.
const KINDS: [(&str, &str); 5] = [
    ("", "services"),
    ("", "pods"),
    ("apps", "deployments"),
    ("apps", "statefulsets"),
    ("apps", "daemonsets"),
];

pub fn can_forward(kind: &KindId) -> bool {
    KINDS.iter().any(|(group, plural)| kind.is(group, plural)) || kind.is("apps", "replicasets")
}

/// Whether ports can be forwarded here. Never in a browser: a page can't listen on a port, and
/// the in-cluster server would open it on the server rather than the user's computer. The
/// backend says so too, but a browser build leaves the feature out whatever it is talking to,
/// the demo included.
pub fn allowed(cx: &App) -> bool {
    !cfg!(target_family = "wasm") && AppState::get(cx).capabilities.read(cx).port_forward
}

/// The port a list cell or container describes, as in `80/TCP`, `8080:30080/TCP` or
/// `http 8080/TCP`.
pub fn port_in(text: &str) -> Option<u16> {
    let last = text.split_whitespace().last()?;
    let number = last.split(['/', ':']).next()?;
    number.parse().ok()
}

/// Opens the dialog, about `target` when there is one and asking for it when not.
pub fn open(target: Option<ObjectRef>, port: Option<u16>, window: &mut Window, cx: &mut App) {
    window.defer(cx, move |window, cx| {
        let dialog = cx.new(|cx| ForwardDialog::new(target, port, window, cx));
        overlays::show_dialog(dialog, window, cx);
    });
}

/// Shows the forwards that are running, under the title bar's button.
pub fn show_panel(position: Point<Pixels>, window: &mut Window, cx: &mut App) {
    let panel = cx.new(ForwardsPanel::new);
    overlays::show_popover(panel, position, window, cx);
}

/// A port the target says it has.
#[derive(Clone, Debug, PartialEq)]
pub struct KnownPort {
    pub port: u16,
    pub name: Option<String>,
    /// What else there is to say, as where a Service sends it.
    pub detail: String,
}

/// The ports in a manifest: a Service's own, or those its pods' containers declare.
pub fn ports_in(manifest: &str, kind: &KindId) -> Vec<KnownPort> {
    let Ok(object) = serde_yaml::from_str::<Value>(manifest) else {
        return Vec::new();
    };
    let text = |value: &Value| match value {
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.clone(),
        _ => String::new(),
    };
    let number = |value: &Value| value.as_u64().and_then(|port| u16::try_from(port).ok());
    if kind.is("", "services") {
        return object["spec"]["ports"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|port| {
                let protocol = port["protocol"].as_str().unwrap_or("TCP");
                let target = match &port["targetPort"] {
                    Value::Null => String::new(),
                    target => format!("to {}", text(target)),
                };
                Some(KnownPort {
                    port: number(&port["port"])?,
                    name: port["name"].as_str().map(str::to_string),
                    detail: [target, protocol.to_string()].join(" ").trim().to_string(),
                })
            })
            .collect();
    }
    let pod = if kind.is("", "pods") {
        &object["spec"]
    } else {
        &object["spec"]["template"]["spec"]
    };
    pod["containers"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|container| {
            let name = container["name"].as_str().unwrap_or_default().to_string();
            container["ports"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(move |port| {
                    Some(KnownPort {
                        port: number(&port["containerPort"])?,
                        name: port["name"].as_str().map(str::to_string),
                        detail: format!("container {name}"),
                    })
                })
        })
        .collect()
}

/// Ports usually spoken to with HTTP, so that the forward can be opened in a browser.
fn looks_like_http(port: u16, name: Option<&str>) -> bool {
    let name = name.unwrap_or_default().to_lowercase();
    ["http", "web", "ui", "metrics", "grpc-web"]
        .iter()
        .any(|word| name.contains(word))
        || matches!(port, 80 | 443 | 3000 | 5000 | 8000 | 8080 | 8443 | 9090)
}

/// How a target is written in the dialog and the list.
fn target_label(target: &ObjectRef) -> String {
    format!("{} {}/{}", target.kind_name, target.namespace, target.name)
}

pub fn address(forward: &PortForward) -> String {
    format!("localhost:{}", forward.local_port)
}

/// Suggests the pods, Services and workloads of the clusters in view.
struct TargetAssist(Rc<RefCell<Vec<(String, String, ObjectRef)>>>);

impl Assist for TargetAssist {
    fn completions(
        &self,
        text: &ropey::Rope,
        _: usize,
        _: bool,
        _: &mut App,
    ) -> Task<Vec<Completion>> {
        let typed = text.to_string().to_lowercase();
        let candidates = self.0.borrow();
        let exact = candidates
            .iter()
            .any(|(label, ..)| label.to_lowercase() == typed);
        let needle = if exact { "" } else { typed.as_str() };
        let mut found: Vec<_> = candidates
            .iter()
            .filter_map(|(label, cluster, _)| {
                score(&label.to_lowercase(), needle).map(|rank| (rank, label, cluster))
            })
            .collect();
        found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
        let replace = 0..text.len_bytes();
        Task::ready(
            found
                .into_iter()
                .take(200)
                .map(|(_, label, cluster)| Completion {
                    label: label.clone().into(),
                    detail: cluster.clone().into(),
                    documentation: "".into(),
                    replace: replace.clone(),
                    insert: label.clone(),
                })
                .collect(),
        )
    }

    fn hover(&self, _: &ropey::Rope, _: usize, _: &mut App) -> Option<Hover> {
        None
    }
}

/// Suggests the ports the target declares; any other number can be typed.
struct PortAssist(Rc<RefCell<Vec<KnownPort>>>);

impl Assist for PortAssist {
    fn completions(
        &self,
        text: &ropey::Rope,
        _: usize,
        explicit: bool,
        _: &mut App,
    ) -> Task<Vec<Completion>> {
        let typed = text.to_string();
        let typed = typed.trim();
        let ports = self.0.borrow();
        let exact = ports.iter().any(|port| port.port.to_string() == typed);
        if exact && !explicit {
            return Task::ready(Vec::new());
        }
        let replace = 0..text.len_bytes();
        Task::ready(
            ports
                .iter()
                .filter(|port| {
                    exact
                        || typed.is_empty()
                        || port.port.to_string().starts_with(typed)
                        || port
                            .name
                            .as_deref()
                            .is_some_and(|name| name.contains(typed))
                })
                .map(|port| Completion {
                    label: port.port.to_string().into(),
                    detail: [port.name.clone().unwrap_or_default(), port.detail.clone()]
                        .join(" ")
                        .trim()
                        .to_string()
                        .into(),
                    documentation: "".into(),
                    replace: replace.clone(),
                    insert: port.port.to_string(),
                })
                .collect(),
        )
    }

    fn hover(&self, _: &ropey::Rope, _: usize, _: &mut App) -> Option<Hover> {
        None
    }
}

/// Asks what to forward and where to, then starts it.
pub struct ForwardDialog {
    /// Set when the dialog was opened about one object, which then can't be changed.
    fixed: bool,
    target: Option<ObjectRef>,
    target_field: Entity<Editor>,
    candidates: Rc<RefCell<Vec<(String, String, ObjectRef)>>>,
    /// Kept open so the candidates stay up to date.
    lists: Vec<Entity<ResourceList>>,
    port_field: Entity<Editor>,
    ports: Rc<RefCell<Vec<KnownPort>>>,
    protocol: ForwardProtocol,
    /// Picked by hand, so changing the port leaves it alone.
    protocol_chosen: bool,
    random: bool,
    local_field: Entity<Editor>,
    error: Option<SharedString>,
    working: Option<Task<()>>,
    loading: Option<Task<()>>,
    focus_handle: FocusHandle,
}

impl EventEmitter<DismissEvent> for ForwardDialog {}

impl Focusable for ForwardDialog {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match self.fixed {
            true => self.port_field.focus_handle(cx),
            false => self.target_field.focus_handle(cx),
        }
    }
}

impl ForwardDialog {
    pub fn new(
        target: Option<ObjectRef>,
        port: Option<u16>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let candidates: Rc<RefCell<Vec<(String, String, ObjectRef)>>> = Rc::default();
        let target_field = editor::text_field("Service, pod or workload", window, cx);
        target_field.update(cx, |field, _| {
            field.set_assist(Rc::new(TargetAssist(candidates.clone())));
            field.set_suggest_on_focus(true);
        });
        cx.subscribe(&target_field, |this, field, event, cx| {
            if *event == EditorEvent::Edited {
                let text = field.read(cx).text();
                let found = this
                    .candidates
                    .borrow()
                    .iter()
                    .find(|(label, ..)| *label == text)
                    .map(|(.., target)| target.clone());
                if found != this.target {
                    this.target = found;
                    this.load_ports(None, cx);
                }
                cx.notify();
            }
        })
        .detach();

        let ports: Rc<RefCell<Vec<KnownPort>>> = Rc::default();
        let port_field = editor::text_field("Port", window, cx);
        port_field.update(cx, |field, _| {
            field.set_assist(Rc::new(PortAssist(ports.clone())));
            field.set_suggest_on_focus(true);
        });
        cx.subscribe(&port_field, |this, _, event, cx| {
            if *event == EditorEvent::Edited {
                this.guess_protocol(cx);
                cx.notify();
            }
        })
        .detach();
        let local_field = editor::text_field("Port on this computer", window, cx);
        cx.subscribe(&local_field, |_, _, event, cx| {
            if *event == EditorEvent::Edited {
                cx.notify();
            }
        })
        .detach();

        let mut lists = Vec::new();
        if target.is_none() {
            let resources = AppState::get(cx).resources.clone();
            for (group, plural) in KINDS {
                let list = resources.update(cx, |resources, cx| {
                    resources.list(&ListKey::kind(group, plural), cx)
                });
                cx.observe(&list, |this, _, cx| this.gather(cx)).detach();
                lists.push(list);
            }
        }
        let mut dialog = Self {
            fixed: target.is_some(),
            target_field,
            candidates,
            lists,
            port_field,
            ports,
            protocol: ForwardProtocol::Tcp,
            protocol_chosen: false,
            random: true,
            local_field,
            error: None,
            working: None,
            loading: None,
            focus_handle: cx.focus_handle(),
            target: target.clone(),
        };
        if let Some(port) = port {
            dialog
                .port_field
                .update(cx, |field, cx| field.set_text(&port.to_string(), cx));
        }
        dialog.gather(cx);
        if target.is_some() {
            dialog.load_ports(port, cx);
        }
        dialog
    }

    #[cfg(test)]
    pub fn fields(&self) -> (Entity<Editor>, Entity<Editor>, Entity<Editor>) {
        (
            self.target_field.clone(),
            self.port_field.clone(),
            self.local_field.clone(),
        )
    }

    #[cfg(test)]
    pub fn protocol(&self) -> ForwardProtocol {
        self.protocol
    }

    #[cfg(test)]
    pub fn choose_local(&mut self, random: bool, cx: &mut Context<Self>) {
        self.random = random;
        cx.notify();
    }

    /// The pods, Services and workloads that could be targets, written as they appear.
    fn gather(&mut self, cx: &mut Context<Self>) {
        let contexts = AppState::get(cx).contexts.read(cx);
        let many = contexts.selected(cx).len() > 1;
        let mut candidates: Vec<(String, String, ObjectRef)> = self
            .lists
            .iter()
            .flat_map(|list| list.read(cx).entries())
            .map(|entry| {
                let object = entry.row.object.clone();
                let cluster = contexts.label(&object.context, cx);
                // With several clusters the label names it, to tell the same name apart, so it
                // isn't said again beside it.
                match many {
                    true => (
                        format!("{} ({cluster})", target_label(&object)),
                        String::new(),
                        object,
                    ),
                    false => (target_label(&object), cluster, object),
                }
            })
            .collect();
        candidates.sort_by(|a, b| a.0.cmp(&b.0));
        candidates.dedup_by(|a, b| a.0 == b.0);
        *self.candidates.borrow_mut() = candidates;
    }

    /// Reads the target's ports to suggest, choosing `wanted` or else the first.
    fn load_ports(&mut self, wanted: Option<u16>, cx: &mut Context<Self>) {
        self.ports.borrow_mut().clear();
        let Some(target) = self.target.clone() else {
            return;
        };
        let request = AppState::get(cx).services.request(Request::GetObject {
            object: target.clone(),
        });
        self.loading = Some(cx.spawn(async move |this, cx| {
            let Ok(Response::Object(detail)) = request.await else {
                return;
            };
            this.update(cx, |this, cx| {
                let ports = ports_in(&detail.manifest, &target.kind);
                let first = ports.first().map(|port| port.port);
                *this.ports.borrow_mut() = ports;
                let empty = this.port_field.read(cx).is_empty();
                if let Some(port) = wanted.or(first).filter(|_| empty || wanted.is_none()) {
                    this.port_field
                        .update(cx, |field, cx| field.set_text(&port.to_string(), cx));
                }
                this.guess_protocol(cx);
                cx.notify();
            })
            .ok();
        }));
    }

    fn port(&self, cx: &App) -> Option<u16> {
        self.port_field
            .read(cx)
            .text()
            .trim()
            .parse()
            .ok()
            .filter(|port| *port > 0)
    }

    fn local_port(&self, cx: &App) -> Result<Option<u16>, &'static str> {
        if self.random {
            return Ok(None);
        }
        match self.local_field.read(cx).text().trim().parse::<u16>() {
            Ok(port) if port > 0 => Ok(Some(port)),
            _ => Err("Choose a port between 1 and 65535"),
        }
    }

    fn guess_protocol(&mut self, cx: &mut Context<Self>) {
        if self.protocol_chosen {
            return;
        }
        if let Some(port) = self.port(cx) {
            let ports = self.ports.borrow();
            let name = ports
                .iter()
                .find(|known| known.port == port)
                .and_then(|known| known.name.clone());
            self.protocol = match looks_like_http(port, name.as_deref()) {
                true => ForwardProtocol::Http,
                false => ForwardProtocol::Tcp,
            };
        }
    }

    fn choose_random(&mut self, random: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.random = random;
        if !random {
            if self.local_field.read(cx).is_empty()
                && let Some(port) = self.port(cx)
            {
                // The same number is the usual choice, where it is free.
                let port = if port < 1024 { port + 8000 } else { port };
                self.local_field
                    .update(cx, |field, cx| field.set_text(&port.to_string(), cx));
            }
            window.focus(&self.local_field.focus_handle(cx), cx);
        }
        cx.notify();
    }

    pub fn start(&mut self, cx: &mut Context<Self>) {
        if self.working.is_some() {
            return;
        }
        let Some(target) = self.target.clone() else {
            self.error = Some("Pick a Service, pod or workload from the list".into());
            return cx.notify();
        };
        let Some(port) = self.port(cx) else {
            self.error = Some("Choose the port to forward".into());
            return cx.notify();
        };
        let local_port = match self.local_port(cx) {
            Ok(port) => port,
            Err(problem) => {
                self.error = Some(problem.into());
                return cx.notify();
            }
        };
        let spec = PortForwardSpec {
            target,
            port,
            local_port,
            protocol: self.protocol,
        };
        let started = AppState::get(cx).forwards.read(cx).start(spec);
        self.error = None;
        self.working = Some(cx.spawn(async move |this, cx| {
            let result = started.await;
            this.update(cx, |this, cx| {
                this.working = None;
                match result {
                    Ok(forward) => {
                        let title = format!("Forwarding {}", address(&forward));
                        let body = format!(
                            "to {} {}, port {}",
                            forward.spec.target.kind_name,
                            forward.spec.target.name,
                            forward.spec.port
                        );
                        AppState::get(cx)
                            .notifications
                            .clone()
                            .update(cx, |notifications, cx| {
                                notifications.push(Tone::Good, title, body, cx)
                            });
                        cx.emit(DismissEvent);
                    }
                    Err(error) => this.error = Some(error.message.into()),
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }
}

/// Two or more choices side by side, one of them on.
fn choices<T: Copy + PartialEq + 'static>(
    id: &'static str,
    options: &[(T, &'static str)],
    on: T,
    cx: &mut Context<ForwardDialog>,
    pick: impl Fn(&mut ForwardDialog, T, &mut Window, &mut Context<ForwardDialog>) + Copy + 'static,
) -> gpui::AnyElement {
    div()
        .flex_none()
        .h(px(28.))
        .p(px(2.))
        .flex()
        .gap(px(2.))
        .rounded_md()
        .border_1()
        .border_color(theme::border())
        .bg(theme::panel())
        .text_size(px(12.))
        .children(options.iter().map(|(value, label)| {
            let (value, label) = (*value, *label);
            let selected = value == on;
            div()
                .id((id, label.len() + label.as_bytes()[0] as usize))
                .debug_selector(move || format!("{id} {label}"))
                .px_2()
                .h_full()
                .flex()
                .items_center()
                .rounded_sm()
                .cursor_pointer()
                .text_color(if selected {
                    theme::text()
                } else {
                    theme::muted()
                })
                .when(selected, |this| this.bg(theme::raised()))
                .when(!selected, |this| {
                    this.hover(|this| this.text_color(theme::text()))
                })
                .on_click(cx.listener(move |this, _, window, cx| pick(this, value, window, cx)))
                .child(label)
        }))
        .into_any_element()
}

impl Render for ForwardDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let label = |text: &'static str| {
            div()
                .text_size(px(12.))
                .text_color(theme::muted())
                .child(text)
        };
        let input = |name: &'static str, field: &Entity<Editor>| {
            div()
                .debug_selector(move || format!("forward {name}"))
                .h(px(28.))
                .px_2()
                .flex()
                .items_center()
                .rounded_md()
                .border_1()
                .border_color(theme::border())
                .bg(theme::background())
                .font_family(theme::MONO)
                .text_size(px(12.))
                .child(div().flex_1().min_w_0().child(field.clone()))
        };
        let target: gpui::AnyElement = match (&self.target, self.fixed) {
            (Some(target), true) => {
                let cluster = AppState::get(cx)
                    .contexts
                    .read(cx)
                    .label(&target.context, cx);
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().font_family(theme::MONO).child(target_label(target)))
                    .child(div().text_color(theme::faint()).child(cluster))
                    .into_any_element()
            }
            _ => input("target", &self.target_field).into_any_element(),
        };
        let unknown =
            !self.fixed && self.target.is_none() && !self.target_field.read(cx).is_empty();
        let ready = self.target.is_some() && self.port(cx).is_some() && self.local_port(cx).is_ok();
        let busy = self.working.is_some();
        let local = choices(
            "local",
            &[(true, "Random"), (false, "Choose")],
            self.random,
            cx,
            |this, random, window, cx| this.choose_random(random, window, cx),
        );
        let protocol = choices(
            "protocol",
            &[
                (ForwardProtocol::Http, "HTTP"),
                (ForwardProtocol::Tcp, "TCP"),
            ],
            self.protocol,
            cx,
            |this, protocol, _, cx| {
                this.protocol = protocol;
                this.protocol_chosen = true;
                cx.notify();
            },
        );
        popover()
            .key_context("Dialog")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &overlays::ConfirmDialog, _, cx| this.start(cx)))
            .on_action(cx.listener(|this, _: &editor::Newline, _, cx| this.start(cx)))
            .on_action(
                cx.listener(|_, _: &crate::components::menu::Cancel, _, cx| cx.emit(DismissEvent)),
            )
            .w(px(460.))
            .p_4()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .text_size(px(15.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child("Forward a port"),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(label("Target"))
                    .child(target)
                    .when(unknown, |this| {
                        this.child(
                            div()
                                .text_size(px(12.))
                                .text_color(theme::warning())
                                .child("Pick one from the list"),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .gap_3()
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(label("Port on the target"))
                            .child(input("port", &self.port_field)),
                    )
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(label("Protocol"))
                            .child(protocol),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(label("Port on this computer"))
                    .child(
                        div()
                            .flex()
                            .gap_3()
                            .child(local)
                            .when(!self.random, |this| {
                                this.child(div().flex_1().child(input("local", &self.local_field)))
                            }),
                    ),
            )
            .children(self.error.clone().map(|error| banner(Tone::Error, error)))
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("cancel", "Cancel")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                    )
                    .child(
                        Button::new("forward", "Forward")
                            .primary()
                            .busy(busy)
                            .disabled(!ready)
                            .on_click(cx.listener(|this, _, _, cx| this.start(cx))),
                    ),
            )
    }
}

/// The forwards running now, with a way to start another.
pub struct ForwardsPanel {
    focus_handle: FocusHandle,
}

impl EventEmitter<DismissEvent> for ForwardsPanel {}

impl Focusable for ForwardsPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ForwardsPanel {
    fn new(cx: &mut Context<Self>) -> Self {
        let forwards = AppState::get(cx).forwards.clone();
        cx.observe(&forwards, |_, _, cx| cx.notify()).detach();
        Self {
            focus_handle: cx.focus_handle(),
        }
    }
}

impl Render for ForwardsPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let state = AppState::get(cx);
        let forwards = state.forwards.read(cx).list().to_vec();
        let contexts = state.contexts.read(cx);
        let rows: Vec<_> = forwards
            .iter()
            .map(|forward| {
                let target = forward.spec.target.clone();
                let cluster = contexts.label(&target.context, cx);
                let id = forward.id.clone();
                let link = format!("http://{}", address(forward));
                let copied = address(forward);
                let http = forward.spec.protocol == ForwardProtocol::Http;
                let connections = match forward.connections {
                    0 => String::new(),
                    1 => " · 1 connection".into(),
                    count => format!(" · {count} connections"),
                };
                div()
                    .id(SharedString::from(forward.id.clone()))
                    .debug_selector({
                        let address = address(forward);
                        move || format!("forward {address}")
                    })
                    .px_3()
                    .py_2()
                    .flex()
                    .items_start()
                    .gap_2()
                    .border_t_1()
                    .border_color(theme::border())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .id("target")
                                            .truncate()
                                            .cursor_pointer()
                                            .hover(|this| this.underline())
                                            .child(format!("{} {}", target.kind_name, target.name))
                                            .on_click(cx.listener(move |_, _, window, cx| {
                                                cx.emit(DismissEvent);
                                                shell::show_object(target.clone(), window, cx);
                                            })),
                                    )
                                    .child(tag(match forward.spec.protocol {
                                        ForwardProtocol::Http => "HTTP",
                                        ForwardProtocol::Tcp => "TCP",
                                    })),
                            )
                            .child(
                                div()
                                    .font_family(theme::MONO)
                                    .text_size(px(12.))
                                    .text_color(theme::accent())
                                    .child(format!(
                                        "{} → {}:{}",
                                        address(forward),
                                        forward.pod,
                                        forward.pod_port
                                    )),
                            )
                            .child(div().text_size(px(11.)).text_color(theme::faint()).child(
                                format!(
                                    "{} · {cluster}{connections}",
                                    forward.spec.target.namespace
                                ),
                            ))
                            .children(forward.error.clone().map(|error| {
                                div()
                                    .text_size(px(11.))
                                    .text_color(theme::warning())
                                    .child(error)
                            })),
                    )
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap_0p5()
                            .when(http, |this| {
                                this.child(
                                    IconButton::new("open", IconName::Globe, "Open in the browser")
                                        .on_click(move |_, _, cx| cx.open_url(&link)),
                                )
                            })
                            .child(
                                IconButton::new("copy", IconName::Copy, "Copy the address")
                                    .on_click(move |_, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            copied.clone(),
                                        ))
                                    }),
                            )
                            .child(
                                IconButton::new(
                                    SharedString::from(format!("stop {id}")),
                                    IconName::Stop,
                                    "Stop forwarding",
                                )
                                .danger()
                                .on_click(move |_, _, cx| {
                                    let forwards = AppState::get(cx).forwards.clone();
                                    forwards.update(cx, |forwards, cx| forwards.stop(&id, cx));
                                }),
                            ),
                    )
            })
            .collect();
        popover()
            .key_context("Menu")
            .track_focus(&self.focus_handle)
            .on_action(
                cx.listener(|_, _: &crate::components::menu::Cancel, _, cx| cx.emit(DismissEvent)),
            )
            .on_mouse_down_out(cx.listener(|_, _, _, cx| cx.emit(DismissEvent)))
            .w(px(400.))
            .flex()
            .flex_col()
            .child(
                div()
                    .px_3()
                    .py_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child("Port forwards"),
                    )
                    .child(
                        Button::new("new-forward", "New")
                            .icon(IconName::Plus)
                            .on_click(cx.listener(|_, _, window, cx| {
                                cx.emit(DismissEvent);
                                open(None, None, window, cx);
                            })),
                    ),
            )
            .when(rows.is_empty(), |this| {
                this.child(
                    div()
                        .px_3()
                        .py_3()
                        .border_t_1()
                        .border_color(theme::border())
                        .text_size(px(12.))
                        .text_color(theme::muted())
                        .child("No ports are being forwarded."),
                )
            })
            .child(
                div()
                    .id("forwards")
                    .max_h(px(420.))
                    .overflow_y_scroll()
                    .children(rows),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_ports_from_cells_and_manifests() {
        assert_eq!(port_in("80/TCP"), Some(80));
        assert_eq!(port_in("80:30080/TCP"), Some(80));
        assert_eq!(port_in("http 8080/TCP"), Some(8080));
        assert_eq!(port_in("none"), None);

        let service = "kind: Service\nspec:\n  ports:\n    - name: http\n      port: 80\n      targetPort: http\n    - port: 5432\n";
        let ports = ports_in(service, &KindId::new("", "v1", "services"));
        assert_eq!(ports.len(), 2);
        assert_eq!(ports[0].port, 80);
        assert_eq!(ports[0].name.as_deref(), Some("http"));
        assert_eq!(ports[0].detail, "to http TCP");

        let deployment = "kind: Deployment\nspec:\n  template:\n    spec:\n      containers:\n        - name: web\n          ports:\n            - name: http\n              containerPort: 8080\n";
        let ports = ports_in(deployment, &KindId::new("apps", "v1", "deployments"));
        assert_eq!(ports[0].port, 8080);
        assert_eq!(ports[0].detail, "container web");

        assert!(looks_like_http(8080, None));
        assert!(looks_like_http(9000, Some("web-ui")));
        assert!(!looks_like_http(5432, Some("postgres")));
    }
}
