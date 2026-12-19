//! One Helm release: what it installed, its values, its manifest and its history.

use editor::Editor;
use gpui::{
    AnyElement, App, Context, Div, Entity, FocusHandle, Focusable, IntoElement, ParentElement,
    Render, ScrollHandle, SharedString, Styled, Task, Window, div, prelude::*, px, relative,
};
use services_api::{ErrorKind, HelmRelease, ObjectRef, Request, Response, ServiceError, Tone};

use crate::{
    assets::IconName,
    components::{
        Button, ScrollbarState, banner, empty, page_header, page_tab, page_tabs, scrollbar,
        section_title, status_label,
    },
    overlays, shell,
    stores::AppState,
    theme,
    time::{age, format},
    workspace::pane::Item,
};

pub fn key(object: &ObjectRef) -> String {
    format!(
        "helm:{}/{}/{}",
        object.context, object.namespace, object.name
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    Overview,
    Values,
    Manifest,
    History,
}

impl Tab {
    const ALL: [(Tab, &'static str); 4] = [
        (Tab::Overview, "Overview"),
        (Tab::Values, "Values"),
        (Tab::Manifest, "Manifest"),
        (Tab::History, "History"),
    ];
}

pub struct HelmReleaseView {
    object: ObjectRef,
    release: Option<HelmRelease>,
    error: Option<ServiceError>,
    tab: Tab,
    /// Whether the values shown include the chart's defaults.
    all_values: bool,
    values: Option<Entity<Editor>>,
    manifest: Option<Entity<Editor>>,
    scroll: ScrollHandle,
    scrollbar: ScrollbarState,
    focus_handle: FocusHandle,
    /// The change being made, as its button says it.
    action: Option<(&'static str, Task<()>)>,
    action_error: Option<SharedString>,
    _load: Task<()>,
}

impl HelmReleaseView {
    pub fn new(object: ObjectRef, _: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut view = Self {
            object,
            release: None,
            error: None,
            tab: Tab::Overview,
            all_values: false,
            values: None,
            manifest: None,
            scroll: ScrollHandle::new(),
            scrollbar: ScrollbarState::default(),
            focus_handle: cx.focus_handle(),
            action: None,
            action_error: None,
            _load: Task::ready(()),
        };
        view.load(cx);
        view
    }

    /// Reads the release again, as it is now.
    pub fn load(&mut self, cx: &mut Context<Self>) {
        let request = AppState::get(cx).services.request(Request::HelmRelease {
            object: self.object.clone(),
        });
        self._load = cx.spawn(async move |this, cx| {
            let answer = request.await;
            this.update(cx, |this, cx| {
                match answer {
                    Ok(Response::HelmRelease(release)) => {
                        this.release = Some(*release);
                        this.error = None;
                        // Shown again from what was read.
                        this.values = None;
                        this.manifest = None;
                    }
                    Ok(other) => log::error!("unexpected answer for a Helm release: {other:?}"),
                    Err(error) => this.error = Some(error),
                }
                cx.notify();
            })
            .ok();
        });
    }

    /// Puts the release back as it was at `revision`, as a new revision.
    pub fn roll_back(&mut self, revision: u32, cx: &mut Context<Self>) {
        let request = Request::HelmRollback {
            object: self.object.clone(),
            revision,
        };
        let done = format!("Rolled {} back to revision {revision}", self.object.name);
        self.perform("Roll back", request, done, cx);
    }

    /// Removes the release and what it installed.
    pub fn uninstall(&mut self, cx: &mut Context<Self>) {
        let request = Request::HelmUninstall {
            object: self.object.clone(),
        };
        let done = format!("Uninstalled {}", self.object.name);
        self.perform("Uninstall", request, done, cx);
    }

    /// Has the backend make a change, says how it went, and reads the release again.
    fn perform(
        &mut self,
        name: &'static str,
        request: Request,
        done: String,
        cx: &mut Context<Self>,
    ) {
        let state = AppState::get(cx).clone();
        let answer = state.services.request(request);
        let failed = format!("{name} failed for {}", self.object.name);
        self.action_error = None;
        let task = cx.spawn(async move |this, cx| {
            let answer = answer.await;
            let (tone, title, body) = match &answer {
                Ok(_) => (Tone::Good, done, "helm finished".to_string()),
                Err(error) => (Tone::Error, failed, error.message.clone()),
            };
            state.notifications.update(cx, |notifications, cx| {
                notifications.push(tone, title, body, cx)
            });
            this.update(cx, |this, cx| {
                this.action = None;
                this.action_error = answer.err().map(|error| error.message.into());
                this.load(cx);
            })
            .ok();
        });
        self.action = Some((name, task));
        cx.notify();
    }

    /// Whether changes are allowed, and there is still a release to change.
    fn can_change(&self, cx: &App) -> bool {
        let gone = self
            .error
            .as_ref()
            .is_some_and(|error| error.kind == ErrorKind::NotFound);
        AppState::get(cx).capabilities.read(cx).edit && !gone
    }

    pub fn object(&self) -> &ObjectRef {
        &self.object
    }

    pub fn release(&self) -> Option<&HelmRelease> {
        self.release.as_ref()
    }

    pub fn select(&mut self, tab: Tab, window: &mut Window, cx: &mut Context<Self>) {
        self.tab = tab;
        self.ensure_editors(window, cx);
        cx.notify();
    }

    fn show_all_values(&mut self, all: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.all_values = all;
        self.values = None;
        self.ensure_editors(window, cx);
        cx.notify();
    }

    /// What the Values and Manifest tabs show, made when first looked at.
    fn ensure_editors(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(release) = &self.release else {
            return;
        };
        let text = match self.tab {
            Tab::Values if self.values.is_none() => match self.all_values {
                true => release.all_values.clone(),
                false => release.values.clone(),
            },
            Tab::Manifest if self.manifest.is_none() => release.manifest.clone(),
            _ => return,
        };
        let editor = cx.new(|cx| {
            let mut editor = Editor::yaml(&text, window, cx);
            editor.set_read_only(true, cx);
            editor
        });
        match self.tab {
            Tab::Values => self.values = Some(editor),
            _ => self.manifest = Some(editor),
        }
    }

    fn render_overview(&self, release: &HelmRelease, cx: &mut Context<Self>) -> AnyElement {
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
        let text = |value: String| div().child(value).into_any_element();
        let when = |seconds: i64| {
            let shown = format!(
                "{} ({} ago)",
                format(seconds, "%e %b %Y, %H:%M"),
                age(seconds)
            );
            shown.trim_start().to_string()
        };
        let cluster = AppState::get(cx)
            .contexts
            .read(cx)
            .label(&self.object.context, cx);
        let mut facts = vec![
            fact("Cluster", text(cluster)),
            fact("Namespace", text(self.object.namespace.to_string())),
            fact(
                "Chart",
                text(format!("{} {}", release.chart, release.chart_version)),
            ),
        ];
        if !release.app_version.is_empty() {
            facts.push(fact("App version", text(release.app_version.clone())));
        }
        facts.push(fact("Revision", text(release.revision.to_string())));
        if !release.description.is_empty() {
            facts.push(fact("Last change", text(release.description.clone())));
        }
        if let Some(seconds) = release.last_deployed {
            facts.push(fact("Updated", text(when(seconds))));
        }
        if let Some(seconds) = release.first_deployed {
            facts.push(fact("Installed", text(when(seconds))));
        }
        let mut sections = vec![section("Release").children(facts)];

        if !release.resources.is_empty() {
            let rows = release.resources.iter().enumerate().map(|(index, object)| {
                let place = match &*object.namespace {
                    "" => String::new(),
                    namespace => namespace.to_string(),
                };
                table_row()
                    .child(cell(1.).child(object.kind_name.to_string()))
                    .child(cell(2.2).child(object_link(
                        ("resource", index),
                        object.clone(),
                        object.name.to_string(),
                    )))
                    .child(cell(1.).text_color(theme::muted()).child(place))
            });
            let header = table_row()
                .border_t_0()
                .bg(theme::panel())
                .text_color(theme::muted())
                .child(cell(1.).child("Kind"))
                .child(cell(2.2).child("Name"))
                .child(cell(1.).child("Namespace"));
            sections.push(
                section(format!("Resources ({})", release.resources.len()))
                    .child(table().child(header).children(rows)),
            );
        }
        if !release.notes.trim().is_empty() {
            sections.push(
                section("Notes").child(
                    div()
                        .p_3()
                        .rounded_lg()
                        .border_1()
                        .border_color(theme::border())
                        .bg(theme::panel())
                        .font_family(theme::MONO)
                        .text_size(px(12.))
                        .whitespace_normal()
                        .children(
                            release
                                .notes
                                .trim_end()
                                .lines()
                                .map(|line| div().min_h(px(16.)).child(line.to_string())),
                        ),
                ),
            );
        }
        self.scrolling(sections)
    }

    fn render_history(&self, release: &HelmRelease, cx: &mut Context<Self>) -> AnyElement {
        let can_change = self.can_change(cx);
        let busy = self.action.is_some();
        let header = table_row()
            .border_t_0()
            .bg(theme::panel())
            .text_color(theme::muted())
            .child(cell(0.5).child("Revision"))
            .child(cell(0.9).child("Status"))
            .child(cell(1.4).child("Chart"))
            .child(cell(0.8).child("App version"))
            .child(cell(0.8).child("Updated"))
            .child(cell(2.).child("Description"))
            .when(can_change, |this| this.child(div().w(px(96.)).flex_none()));
        let current = release.revision;
        let name = self.object.name.clone();
        let rows = release.history.iter().map(|revision| {
            let number = revision.revision;
            let roll_back = (can_change && number != current).then(|| {
                let name = name.clone();
                Button::new(("roll-back", number as usize), "Roll back")
                    .icon(IconName::Undo)
                    .disabled(busy)
                    .tooltip(format!("Put {name} back as it was at revision {number}"))
                    .on_click(cx.listener(move |_, _, window, cx| {
                        let this = cx.entity();
                        overlays::confirm(
                            format!("Roll {name} back to revision {number}?"),
                            format!(
                                "helm applies revision {number}'s manifest again, as a new revision \
                                 {}, and runs the chart's rollback hooks. Objects it no longer \
                                 includes are deleted.",
                                current + 1
                            ),
                            "Roll back",
                            window,
                            cx,
                            move |_, cx| this.update(cx, |this, cx| this.roll_back(number, cx)),
                        );
                    }))
            });
            table_row()
                .child(cell(0.5).child(revision.revision.to_string()))
                .child(status_label(cell(0.9), &revision.status))
                .child(cell(1.4).child(revision.chart.clone()))
                .child(cell(0.8).child(revision.app_version.clone()))
                .child(cell(0.8).child(revision.updated.map(age).unwrap_or_default()))
                .child(
                    cell(2.)
                        .text_color(theme::muted())
                        .child(revision.description.clone()),
                )
                .when(can_change, |this| {
                    this.child(div().w(px(96.)).flex_none().children(roll_back))
                })
        });
        let note = div()
            .mt_2()
            .text_size(px(12.))
            .text_color(theme::faint())
            .child("Helm keeps only the latest revisions, ten unless told otherwise.");
        self.scrolling(vec![
            section("Revisions")
                .child(table().child(header).children(rows))
                .child(note),
        ])
    }

    fn render_values(&self, release: &HelmRelease, cx: &mut Context<Self>) -> AnyElement {
        let choice = |id: &'static str, label: &'static str, all: bool| {
            let on = self.all_values == all;
            div()
                .id(id)
                .px_2()
                .rounded_sm()
                .text_color(if on { theme::text() } else { theme::muted() })
                .when(on, |this| this.bg(theme::raised()))
                .cursor_pointer()
                .hover(|this| this.text_color(theme::text()))
                .on_click(
                    cx.listener(move |this, _, window, cx| this.show_all_values(all, window, cx)),
                )
                .child(label)
        };
        let shown = match self.all_values {
            true => &release.all_values,
            false => &release.values,
        };
        let bar = div()
            .flex_none()
            .flex()
            .items_center()
            .gap_0p5()
            .px_4()
            .py_2()
            .text_size(px(12.))
            .child(choice("given", "Given at install or upgrade", false))
            .child(choice("all", "With the chart's defaults", true));
        let body = match (&self.values, shown.trim().is_empty()) {
            (_, true) if !self.all_values => {
                empty("No values were given; the chart's defaults were used.").into_any_element()
            }
            (_, true) => empty("The chart has no values.").into_any_element(),
            (Some(editor), false) => div()
                .flex_1()
                .min_h_0()
                .child(editor.clone())
                .into_any_element(),
            (None, false) => empty("Loading…").into_any_element(),
        };
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(bar)
            .child(body)
            .into_any_element()
    }

    fn scrolling(&self, sections: Vec<Div>) -> AnyElement {
        let details = div()
            .id("release")
            .size_full()
            .overflow_y_scroll()
            .restrict_scroll_to_axis()
            .track_scroll(&self.scroll)
            .p_4()
            .flex()
            .flex_col()
            .gap_6()
            .children(sections.into_iter().map(|section| section.flex_none()));
        div()
            .flex_1()
            .min_h_0()
            .relative()
            .child(details)
            .child(scrollbar(
                &self.scroll,
                &self.scrollbar,
                gpui::Axis::Vertical,
            ))
            .into_any_element()
    }
}

fn section(title: impl Into<SharedString>) -> Div {
    div().child(section_title(title).mb_2())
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

fn cell(width: f32) -> Div {
    div()
        .flex_basis(relative(0.))
        .flex_grow(width)
        .min_w_0()
        .truncate()
}

fn object_link(
    id: impl Into<gpui::ElementId>,
    object: ObjectRef,
    text: impl Into<SharedString>,
) -> impl IntoElement {
    div()
        .id(id)
        .truncate()
        .text_color(theme::accent())
        .cursor_pointer()
        .hover(|this| this.underline())
        .child(text.into())
        .on_click(move |_, window, cx| shell::show_object(object.clone(), window, cx))
}

impl Focusable for HelmReleaseView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Item for HelmReleaseView {
    fn title(&self, _: &App) -> SharedString {
        SharedString::from(self.object.name.clone())
    }

    fn tag(&self, _: &App) -> Option<SharedString> {
        Some("Helm".into())
    }

    fn tooltip(&self, cx: &App) -> SharedString {
        let cluster = AppState::get(cx)
            .contexts
            .read(cx)
            .label(&self.object.context, cx);
        format!(
            "Helm release {}\n{} on {cluster}",
            self.object.name, self.object.namespace
        )
        .into()
    }

    fn key(&self, _: &App) -> String {
        key(&self.object)
    }
}

impl Render for HelmReleaseView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The release may have been read after its tab was chosen.
        self.ensure_editors(window, cx);
        let page = div()
            .size_full()
            .flex()
            .flex_col()
            .track_focus(&self.focus_handle);
        let Some(release) = self.release.clone() else {
            return page.child(match &self.error {
                Some(error) => empty(error.message.clone()),
                None => empty("Loading…"),
            });
        };
        let reload = Button::new("reload", "Reload")
            .icon(IconName::Restart)
            .tooltip("Read the release again")
            .on_click(cx.listener(|this, _, _, cx| this.load(cx)));
        let busy = self.action.as_ref().map(|(name, _)| *name);
        let uninstall = self.can_change(cx).then(|| {
            let name = self.object.name.clone();
            let cluster = AppState::get(cx)
                .contexts
                .read(cx)
                .label(&self.object.context, cx);
            let place = format!("{} on {cluster}", self.object.namespace);
            Button::new("uninstall", "Uninstall")
                .icon(IconName::Trash)
                .danger()
                .busy(busy == Some("Uninstall"))
                .disabled(busy.is_some())
                .on_click(cx.listener(move |_, _, window, cx| {
                    let this = cx.entity();
                    overlays::confirm(
                        format!("Uninstall {name}?"),
                        format!(
                            "helm removes everything the release installed in {place}, runs the \
                             chart's delete hooks, and forgets its history. Objects the chart \
                             marks to keep stay. It can't be undone."
                        ),
                        "Uninstall",
                        window,
                        cx,
                        move |_, cx| this.update(cx, |this, cx| this.uninstall(cx)),
                    );
                }))
        });
        let header = page_header(SharedString::from(self.object.name.clone()))
            .child(status_label(div(), &release.status).flex_none())
            .child(
                div()
                    .flex_none()
                    .text_color(theme::muted())
                    .child(format!("{} {}", release.chart, release.chart_version)),
            )
            .child(div().flex_1())
            .child(
                div()
                    .flex_none()
                    .flex()
                    .gap_2()
                    .when(busy == Some("Roll back"), |this| {
                        this.child(Button::new("rolling-back", "Rolling back").busy(true))
                    })
                    .child(reload)
                    .children(uninstall),
            );
        let bar = page_tabs().children(Tab::ALL.into_iter().map(|(tab, label)| {
            page_tab(label, label, self.tab == tab)
                .on_click(cx.listener(move |this, _, window, cx| this.select(tab, window, cx)))
        }));
        let body = match self.tab {
            Tab::Overview => self.render_overview(&release, cx),
            Tab::Values => self.render_values(&release, cx),
            Tab::Manifest => match &self.manifest {
                Some(editor) => div()
                    .flex_1()
                    .min_h_0()
                    .child(editor.clone())
                    .into_any_element(),
                None => empty("Loading…").into_any_element(),
            },
            Tab::History => self.render_history(&release, cx),
        };
        page.child(header)
            .child(bar)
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
