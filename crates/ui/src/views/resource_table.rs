mod marks;

use std::{
    cmp::Ordering,
    collections::{BTreeSet, HashMap, HashSet},
    ops::Range,
    rc::Rc,
    sync::Arc,
};

use futures::StreamExt as _;
use gpui::{
    AnyElement, App, Axis, ClipboardItem, Context, Entity, FocusHandle, Focusable, IntoElement,
    MouseButton, ParentElement, Pixels, Render, ScrollHandle, ScrollStrategy, SharedString, Styled,
    Task, UniformListScrollHandle, Window, actions, div, point, prelude::*, px, uniform_list,
};
use services_api::{Column, ErrorKind, Request, Tone};

use marks::Marks;

use super::{
    create_view,
    filter_bar::{FilterBar, Filters, FiltersChanged, Labels, labels, property},
    port_forward,
};
use crate::{
    assets::IconName,
    components::{
        Button, Icon, MenuItem, OneWayScroll as _, ScrollbarState, banner, checkbox, empty,
        pods_bar, scrollbar, spinner, status_label,
    },
    nav, overlays,
    picker::{Picker, PickerItem},
    shell,
    stores::{
        AppState,
        contexts::Selected,
        resources::{Entry, ListKey, ResourceList},
    },
    theme, time,
    workspace::pane::Item,
};

actions!(
    table,
    [
        SelectNext,
        SelectPrevious,
        OpenSelected,
        FocusFilter,
        ToggleMark,
        MarkNext,
        MarkPrevious,
        MarkAll,
        ClearMarks,
        DeleteMarked
    ]
);

const ROW_HEIGHT: f32 = 30.;
const PADDING: f32 = 12.;
const TICK_WIDTH: f32 = 26.;
/// Enough to get through a long list quickly without flooding the API server.
const DELETE_AT_ONCE: usize = 8;

#[derive(Clone, Debug, PartialEq)]
struct TableColumn {
    name: SharedString,
    width: f32,
    grows: bool,
    numeric: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct Sort {
    column: SharedString,
    descending: bool,
}

/// The rows to show, worked out away from the main thread because a cluster can have a lot.
#[derive(Default)]
struct Prepared {
    rows: Vec<Entry>,
    columns: Vec<TableColumn>,
    total: usize,
    labels: Labels,
}

pub struct ResourceTable {
    key: ListKey,
    list: Entity<ResourceList>,
    filter_bar: Entity<FilterBar>,
    sort: Sort,
    prepared: Rc<Prepared>,
    prepare: Option<Task<()>>,
    /// The inputs changed while `prepare` was running.
    stale: bool,
    /// The list's version the rows were last prepared from.
    prepared_version: Option<usize>,
    /// The row the keyboard is on, or that was opened last.
    selected: Option<Arc<str>>,
    /// The rows ticked to do something to all of them.
    marks: Marks,
    deleting: bool,
    delete_error: Option<SharedString>,
    focus_handle: FocusHandle,
    scroll: UniformListScrollHandle,
    horizontal: ScrollHandle,
    scrollbars: (ScrollbarState, ScrollbarState),
    _ages: Task<()>,
}

impl ResourceTable {
    /// A button for making a new object of the kind listed, where changes are allowed. On a list
    /// of several kinds it asks which.
    fn render_create(&self, cx: &mut Context<Self>) -> Option<Button> {
        let helm = matches!(&self.key, ListKey::Kind { group, plural } if services_api::KindId::new(group, "", plural).is_helm_release());
        if !AppState::get(cx).capabilities.read(cx).edit || helm {
            return None;
        }
        let kinds = match &self.key {
            ListKey::Workloads => create_view::kinds_to_create(true, cx),
            ListKey::Kind { group, plural } => create_view::kinds_to_create(false, cx)
                .into_iter()
                .filter(|kind| kind.id.group == *group && kind.id.plural == *plural)
                .collect(),
        };
        let namespaces = &self.filter_bar.read(cx).filters().namespaces;
        // A new object goes where the list is looking, when it looks in one place.
        let namespace = (namespaces.len() == 1)
            .then(|| {
                namespaces
                    .iter()
                    .next()
                    .map(|namespace| namespace.to_string())
            })
            .flatten();
        let tooltip = match kinds.as_slice() {
            [] => "Nothing to create here yet".to_string(),
            [kind] => format!("Write a new {}", kind.name),
            _ => "Write a new workload".to_string(),
        };
        let disabled = kinds.is_empty();
        Some(
            Button::new("create", "Create")
                .icon(IconName::Plus)
                .tooltip(tooltip)
                .disabled(disabled)
                .on_click(cx.listener(move |_, event: &gpui::ClickEvent, window, cx| {
                    let list = cx.entity_id();
                    let open = {
                        let namespace = namespace.clone();
                        move |kind: services_api::Kind, window: &mut Window, cx: &mut App| {
                            let contexts = create_view::contexts_serving(&kind, cx);
                            create_view::open(
                                kind,
                                contexts,
                                namespace.clone(),
                                Some(list),
                                window,
                                cx,
                            )
                        }
                    };
                    if let [kind] = kinds.as_slice() {
                        return open(kind.clone(), window, cx);
                    }
                    let items = kinds
                        .iter()
                        .map(|kind| {
                            let (kind, open) = (kind.clone(), open.clone());
                            MenuItem::plain(kind.name.to_string(), move |window, cx| {
                                open(kind.clone(), window, cx)
                            })
                        })
                        .collect();
                    overlays::show_menu(items, event.position(), window, cx);
                })),
        )
    }
}

pub fn key(list: &ListKey) -> String {
    match list {
        ListKey::Workloads => "list:workloads".into(),
        ListKey::Kind { group, plural } => format!("list:{group}/{plural}"),
    }
}

impl ResourceTable {
    pub fn new(
        key: ListKey,
        filters: Filters,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let state = AppState::get(cx).clone();
        let list = state
            .resources
            .update(cx, |resources, cx| resources.list(&key, cx));
        let filter_bar = cx.new(|cx| FilterBar::new(list.clone(), filters, window, cx));
        cx.observe(&list, |this, list, cx| {
            if this.prepared_version == Some(list.read(cx).version()) {
                // Only the highlights faded.
                cx.notify();
            } else {
                this.prepare(cx);
            }
        })
        .detach();
        cx.observe(&state.contexts, |this, _, cx| this.prepare(cx))
            .detach();
        cx.observe(&state.capabilities, |_, _, cx| cx.notify())
            .detach();
        cx.subscribe(&filter_bar, |this, _, _: &FiltersChanged, cx| {
            this.prepare(cx)
        })
        .detach();
        let mut table = Self {
            key,
            list,
            filter_bar,
            sort: Sort {
                column: "Name".into(),
                descending: false,
            },
            prepared: Rc::default(),
            prepare: None,
            stale: false,
            prepared_version: None,
            selected: None,
            marks: Marks::default(),
            deleting: false,
            delete_error: None,
            focus_handle: cx.focus_handle(),
            scroll: UniformListScrollHandle::new(),
            horizontal: ScrollHandle::new(),
            scrollbars: Default::default(),
            _ages: time::keep_ages_current(cx, |table: &Self, cx| table.list.read(cx).newest()),
        };
        table.prepare(cx);
        table
    }

    pub fn filters(&self, cx: &App) -> Filters {
        self.filter_bar.read(cx).filters().clone()
    }

    pub fn set_filters(&mut self, filters: Filters, cx: &mut Context<Self>) {
        self.filter_bar
            .update(cx, |bar, cx| bar.set_filters(filters, cx));
    }

    fn prepare(&mut self, cx: &mut Context<Self>) {
        cx.notify();
        if self.prepare.is_some() {
            self.stale = true;
            return;
        }
        let list = self.list.read(cx);
        self.prepared_version = Some(list.version());
        let workloads = self.key == ListKey::Workloads;
        // Different kinds side by side only have the common columns in common.
        let columns = if workloads {
            Vec::new()
        } else {
            list.columns()
        };
        let entries = list.entries();
        let filters = self.filters(cx);
        let (sort, labels) = (self.sort.clone(), labels(cx));
        let work = cx.background_spawn(async move {
            prepare(entries, columns, &filters, &sort, labels, workloads)
        });
        self.prepare = Some(cx.spawn(async move |this, cx| {
            let prepared = work.await;
            this.update(cx, |this, cx| {
                this.prepare = None;
                this.prepared = Rc::new(prepared);
                this.marks.keep_only(&this.prepared.rows);
                cx.notify();
                if std::mem::take(&mut this.stale) {
                    this.prepare(cx);
                }
            })
            .ok();
        }));
    }

    fn sort_by(&mut self, column: &SharedString, cx: &mut Context<Self>) {
        if self.sort.column == *column {
            self.sort.descending = !self.sort.descending;
        } else {
            self.sort = Sort {
                column: column.clone(),
                descending: false,
            };
        }
        self.prepare(cx);
    }

    fn step(&mut self, forward: bool, mark: bool, cx: &mut Context<Self>) {
        let rows = &self.prepared.rows;
        if rows.is_empty() {
            return;
        }
        let current = self
            .selected
            .as_ref()
            .and_then(|uid| rows.iter().position(|entry| entry.row.uid == *uid));
        let next = match (current, forward) {
            (None, _) => 0,
            (Some(index), true) => (index + 1).min(rows.len() - 1),
            (Some(index), false) => index.saturating_sub(1),
        };
        if mark && can_edit(cx) {
            self.delete_error = None;
            self.marks.step(current.unwrap_or(next), next, rows);
        } else {
            self.marks.forget_anchor();
        }
        self.selected = Some(rows[next].row.uid.clone());
        self.scroll.scroll_to_item(next, ScrollStrategy::Nearest);
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn marked_names(&self) -> Vec<String> {
        let rows = self.marked();
        rows.iter()
            .map(|entry| entry.row.object.name.to_string())
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn shown_names(&self) -> Vec<String> {
        let rows = self.prepared.rows.iter();
        rows.map(|entry| entry.row.object.name.to_string())
            .collect()
    }

    /// How far the rows have been moved, across and down.
    #[cfg(test)]
    pub(crate) fn scroll_position(&self) -> gpui::Point<Pixels> {
        let rows = self.scroll.0.borrow().base_handle.offset();
        point(self.horizontal.offset().x, rows.y)
    }

    fn open_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let entry = self
            .prepared
            .rows
            .iter()
            .find(|entry| Some(&entry.row.uid) == self.selected.as_ref());
        if let Some(entry) = entry {
            shell::show_object_beside(cx.entity_id(), entry.row.object.clone(), window, cx);
        }
    }

    fn change_marks(
        &mut self,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Marks, &[Entry], Option<&Arc<str>>),
    ) {
        if !can_edit(cx) {
            return;
        }
        self.delete_error = None;
        change(&mut self.marks, &self.prepared.rows, self.selected.as_ref());
        cx.notify();
    }

    fn mark_row(&mut self, uid: &Arc<str>, range: bool, cx: &mut Context<Self>) {
        self.change_marks(cx, |marks, rows, selected| match range {
            true => marks.extend_to(uid, selected, rows),
            false => marks.toggle(uid),
        });
        self.selected = Some(uid.clone());
    }

    fn marked(&self) -> Vec<Entry> {
        let rows = self.prepared.rows.iter();
        rows.filter(|entry| self.marks.contains(&entry.row.uid))
            .cloned()
            .collect()
    }

    /// The ticked rows, or the one the keyboard is on if there are none.
    fn delete_marked(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut entries = self.marked();
        if entries.is_empty() {
            let rows = self.prepared.rows.iter();
            entries.extend(
                rows.filter(|entry| Some(&entry.row.uid) == self.selected.as_ref())
                    .cloned(),
            );
        }
        self.confirm_delete(entries, window, cx);
    }

    fn confirm_delete(&self, entries: Vec<Entry>, window: &mut Window, cx: &mut Context<Self>) {
        // Uninstalling a release is Helm's to do: deleting what it made would leave its record.
        let entries: Vec<_> = entries
            .into_iter()
            .filter(|entry| !entry.row.object.kind.is_helm_release())
            .collect();
        if entries.is_empty() || self.deleting || !can_edit(cx) {
            return;
        }
        let contexts = AppState::get(cx).contexts.read(cx);
        let place = |entry: &Entry| {
            let object = &entry.row.object;
            let cluster = contexts.label(&object.context, cx);
            match &*object.namespace {
                "" => cluster,
                namespace => format!("{namespace} on {cluster}"),
            }
        };
        let (title, body, items) = match entries.as_slice() {
            [entry] => {
                let object = &entry.row.object;
                let place = place(entry);
                (
                    format!("Delete {}?", object.name),
                    format!(
                        "This removes the {} from {place}. It can't be undone.",
                        object.kind_name
                    ),
                    Vec::new(),
                )
            }
            _ => {
                let workloads = self.key == ListKey::Workloads;
                let what = match workloads {
                    true => "workloads".into(),
                    false => nav::list_label(&self.key, &shell::kinds(cx)),
                };
                let clusters: BTreeSet<_> = entries
                    .iter()
                    .map(|entry| contexts.label(&entry.row.object.context, cx))
                    .collect();
                let clusters = clusters.into_iter().collect::<Vec<_>>().join(", ");
                let items = entries.iter().map(|entry| {
                    let object = &entry.row.object;
                    let kind = match workloads {
                        true => format!("{} ", object.kind_name),
                        false => String::new(),
                    };
                    format!("{kind}{} in {}", object.name, place(entry)).into()
                });
                (
                    format!("Delete {} {what}?", entries.len()),
                    format!("This removes all of these from {clusters}. It can't be undone."),
                    items.collect(),
                )
            }
        };
        let this = cx.entity();
        overlays::confirm_all(title, body, items, "Delete", window, cx, move |_, cx| {
            this.update(cx, |this, cx| this.delete(entries.clone(), cx))
        });
    }

    fn delete(&mut self, mut entries: Vec<Entry>, cx: &mut Context<Self>) {
        // One that went away while the question was open may have been replaced by another of
        // the same name, as in a StatefulSet, which nobody agreed to delete.
        let current: HashSet<_> = self.list.read(cx).uids().cloned().collect();
        entries.retain(|entry| current.contains(&entry.row.uid));
        if entries.is_empty() || self.deleting {
            return;
        }
        self.deleting = true;
        self.delete_error = None;
        cx.notify();
        let state = AppState::get(cx).clone();
        let total = entries.len();
        // Not tied to the table, since closing its tab shouldn't leave the job half done.
        cx.spawn(async move |this, cx| {
            let services = state.services.clone();
            let mut results = futures::stream::iter(entries)
                .map(|entry| {
                    let object = entry.row.object.clone();
                    let request = services.request(Request::Delete { object });
                    async move { (entry, request.await) }
                })
                .buffer_unordered(DELETE_AT_ONCE);
            let mut failures = Vec::new();
            while let Some((entry, result)) = results.next().await {
                let error = match result {
                    // It went along with its owner, as the jobs of a cron job do.
                    Err(error) if error.kind == ErrorKind::NotFound => None,
                    result => result.err(),
                };
                this.update(cx, |this, cx| {
                    match &error {
                        Some(_) => this.marks.add(entry.row.uid.clone()),
                        None => this.marks.remove(&entry.row.uid),
                    }
                    cx.notify();
                })
                .ok();
                if let Some(error) = error {
                    failures.push(format!("{}: {}", entry.row.object.name, error.message));
                }
            }
            let title = match total {
                1 => "Delete failed".to_string(),
                _ => format!("{} of {total} could not be deleted", failures.len()),
            };
            let more = failures.len().saturating_sub(5);
            let mut message = failures.iter().take(5).cloned().collect::<Vec<_>>();
            if more > 0 {
                message.push(format!("and {more} more"));
            }
            let message = message.join("\n");
            this.update(cx, |this, cx| {
                this.deleting = false;
                this.delete_error =
                    (!failures.is_empty()).then(|| format!("{title}. {message}").into());
                // The rows may have gone before the last answer came.
                this.marks.keep_only(&this.prepared.rows);
                cx.notify();
            })
            .ok();
            if !failures.is_empty() {
                state.notifications.update(cx, |notifications, cx| {
                    notifications.push(Tone::Error, title, message, cx)
                });
            }
        })
        .detach();
    }

    fn pick_namespace(
        &mut self,
        event: &gpui::ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let bar = self.filter_bar.clone();
        let every = PickerItem::new("All namespaces", {
            let bar = bar.clone();
            move |_, cx| bar.update(cx, |bar, cx| bar.set_namespaces(BTreeSet::new(), cx))
        })
        .ticked({
            let bar = bar.clone();
            move |cx| bar.read(cx).filters().namespaces.is_empty()
        });
        // Those chosen stay in the list even once nothing in them is left to show, so they can
        // be taken away again.
        let mut namespaces = self.list.read(cx).namespaces();
        namespaces.extend(bar.read(cx).filters().namespaces.iter().cloned());
        let items = std::iter::once(every)
            .chain(namespaces.into_iter().map(|namespace| {
                PickerItem::new(namespace.to_string(), {
                    let (bar, namespace) = (bar.clone(), namespace.clone());
                    move |_, cx| {
                        bar.update(cx, |bar, cx| bar.toggle_namespace(namespace.clone(), cx))
                    }
                })
                .ticked({
                    let bar = bar.clone();
                    move |cx| bar.read(cx).filters().namespaces.contains(&namespace)
                })
            }))
            .collect();
        let picker = cx.new(|cx| Picker::new("Find a namespace", 280., items, window, cx));
        overlays::show_popover(
            picker,
            event.position() + point(px(-20.), px(16.)),
            window,
            cx,
        );
    }

    fn row_menu(
        &mut self,
        entry: &Entry,
        position: gpui::Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selected = Some(entry.row.uid.clone());
        cx.notify();
        let this = cx.entity();
        if self.marks.len() > 1 && self.marks.contains(&entry.row.uid) {
            let count = self.marks.len();
            let names: Vec<_> = self
                .marked()
                .iter()
                .map(|entry| entry.row.object.name.to_string())
                .collect();
            let items = vec![
                MenuItem::new(
                    format!("Copy {count} names"),
                    IconName::Copy,
                    move |_, cx| cx.write_to_clipboard(ClipboardItem::new_string(names.join("\n"))),
                ),
                MenuItem::new(
                    format!("Delete {count} items…"),
                    IconName::Trash,
                    move |window, cx| this.update(cx, |this, cx| this.delete_marked(window, cx)),
                )
                .danger(),
            ];
            return overlays::show_menu(items, position, window, cx);
        }
        let object = entry.row.object.clone();
        let name = object.name.clone();
        let list = cx.entity_id();
        let mut items = vec![
            MenuItem::new("Open", IconName::File, {
                let object = object.clone();
                move |window, cx| {
                    shell::show_object_beside(list, object.clone(), window, cx);
                }
            }),
            MenuItem::new("Copy name", IconName::Copy, move |_, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(name.to_string()))
            }),
        ];
        if object.kind.runs_pods() && AppState::get(cx).capabilities.read(cx).shell {
            let object = object.clone();
            items.push(MenuItem::new(
                "Open shell",
                IconName::Terminal,
                move |window, cx| {
                    shell::show_object_tab_beside(list, object.clone(), "Shell", window, cx)
                },
            ));
        }
        if port_forward::allowed(cx) && port_forward::can_forward(&object.kind) {
            let object = object.clone();
            items.push(MenuItem::new(
                "Forward port…",
                IconName::Network,
                move |window, cx| port_forward::open(Some(object.clone()), None, window, cx),
            ));
        }
        if !object.namespace.is_empty() {
            let bar = self.filter_bar.clone();
            let namespace = object.namespace.clone();
            let label = format!("Only show {namespace}");
            items.push(MenuItem::new(label, IconName::Search, move |_, cx| {
                let only = BTreeSet::from([namespace.clone()]);
                bar.update(cx, |bar, cx| bar.set_namespaces(only, cx))
            }));
        }
        if can_edit(cx) && object.kind.is_helm_release() {
            items.push(MenuItem::Separator);
            items.push(
                MenuItem::new("Uninstall…", IconName::Trash, move |window, cx| {
                    uninstall_release(object.clone(), window, cx)
                })
                .danger(),
            );
        } else if can_edit(cx) {
            let entry = entry.clone();
            items.push(MenuItem::Separator);
            items.push(
                MenuItem::new("Delete…", IconName::Trash, move |window, cx| {
                    this.update(cx, |this, cx| {
                        this.confirm_delete(vec![entry.clone()], window, cx)
                    })
                })
                .danger(),
            );
        }
        overlays::show_menu(items, position, window, cx);
    }

    fn render_header(
        &self,
        prepared: &Prepared,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let cells: Vec<_> = prepared
            .columns
            .iter()
            .enumerate()
            .map(|(index, column)| {
                let sorted = self.sort.column == column.name;
                let name = column.name.clone();
                cell(column)
                    .id(("column", index))
                    .flex()
                    .items_center()
                    .gap_1()
                    .when(column.numeric, |this| this.justify_end())
                    .cursor_pointer()
                    .hover(|this| this.text_color(theme::text()))
                    .when(sorted, |this| this.text_color(theme::text()))
                    .child(div().truncate().child(column.name.clone()))
                    .when(sorted, |this| {
                        let icon = if self.sort.descending {
                            IconName::ArrowDown
                        } else {
                            IconName::ArrowUp
                        };
                        this.child(Icon::new(icon).size(11.))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| this.sort_by(&name, cx)))
            })
            .collect();
        div()
            .flex_none()
            .flex()
            .items_center()
            .h(px(30.))
            .px(px(6.))
            .bg(theme::panel())
            .border_b_1()
            .border_color(theme::border())
            .text_size(px(12.))
            .text_color(theme::muted())
            .when(can_edit(cx), |this| {
                let state = self.marks.state(&prepared.rows);
                this.child(
                    tick_cell("all", state)
                        .debug_selector(|| "tick all".into())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.change_marks(cx, |marks, rows, _| marks.toggle_all(rows))
                        })),
                )
            })
            .children(cells)
    }

    fn render_rows(
        &mut self,
        range: Range<usize>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let prepared = self.prepared.clone();
        let list = self.list.read(cx);
        let editable = can_edit(cx);
        let rows: Vec<_> = range
            .filter_map(|index| {
                let entry = prepared.rows.get(index)?.clone();
                let changed = list.recently_changed(&entry.row.uid);
                Some((index, entry, changed))
            })
            .collect();
        rows.into_iter()
            .map(|(index, entry, changed)| {
                let selected = self.selected.as_ref() == Some(&entry.row.uid);
                let object = entry.row.object.clone();
                let uid = entry.row.uid.clone();
                let marked = self.marks.contains(&uid);
                let tick = editable.then(|| {
                    let uid = uid.clone();
                    let state = match marked {
                        true => Selected::All,
                        false => Selected::None,
                    };
                    tick_cell("tick", state)
                        .debug_selector(|| format!("tick {}", entry.row.object.name))
                        .on_click(cx.listener(move |this, event: &gpui::ClickEvent, _, cx| {
                            cx.stop_propagation();
                            this.mark_row(&uid, event.modifiers().shift, cx);
                        }))
                });
                div()
                    .id(index)
                    .w_full()
                    .h(px(ROW_HEIGHT))
                    .flex()
                    .items_center()
                    .px(px(6.))
                    .border_b_1()
                    .border_color(theme::row_border())
                    .when(changed, |this| this.bg(theme::accent().opacity(0.1)))
                    .when(marked, |this| this.bg(theme::accent().opacity(0.14)))
                    .when(selected, |this| this.bg(theme::selected()))
                    .hover(|this| {
                        this.bg(match (selected, marked) {
                            (true, _) => theme::selected(),
                            (_, true) => theme::accent().opacity(0.2),
                            _ => theme::hover(),
                        })
                    })
                    .cursor_pointer()
                    .debug_selector(|| format!("row {}", entry.row.object.name))
                    .children(tick)
                    .children(
                        prepared.columns.iter().map(|column| {
                            render_cell(cell(column), &entry, column, &prepared.labels)
                        }),
                    )
                    .on_click(
                        cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                            let modifiers = event.modifiers();
                            if editable && (modifiers.secondary(cx) || modifiers.shift) {
                                return this.mark_row(&uid, modifiers.shift, cx);
                            }
                            this.marks.forget_anchor();
                            this.selected = Some(uid.clone());
                            cx.notify();
                            shell::show_object_beside(cx.entity_id(), object.clone(), window, cx);
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                            this.row_menu(&entry, event.position, window, cx)
                        }),
                    )
                    .into_any_element()
            })
            .collect()
    }

    fn render_body(&self, prepared: &Prepared, cx: &mut Context<Self>) -> AnyElement {
        let state = AppState::get(cx);
        let contexts = state.contexts.read(cx);
        let list = self.list.read(cx);
        if prepared.rows.is_empty() {
            let text = if contexts.selected(cx).is_empty() {
                "Select a context on the left to connect to it.".to_string()
            } else if list.is_loading()
                || self.prepare.is_some()
                || !list.has_feeds() && connecting(cx)
            {
                return div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(spinner(18.))
                    .into_any_element();
            } else if !list.has_feeds() {
                "None of the selected clusters serve this kind, or they can't be reached.".into()
            } else if prepared.total > 0 {
                format!("None of the {} items match the filters.", prepared.total)
            } else {
                "There is nothing here.".into()
            };
            return empty(text).into_any_element();
        }
        let width: f32 = prepared
            .columns
            .iter()
            .map(|column| column.width)
            .sum::<f32>()
            + if can_edit(cx) { TICK_WIDTH } else { 0. }
            + 12.;
        div()
            .relative()
            .size_full()
            .child(
                div()
                    .id("horizontal")
                    .size_full()
                    .overflow_x_scroll()
                    .restrict_scroll_to_axis()
                    .track_scroll(&self.horizontal)
                    .child(
                        div()
                            .min_w(px(width))
                            .w_full()
                            .h_full()
                            .flex()
                            .flex_col()
                            .child(self.render_header(prepared, cx))
                            .child(
                                uniform_list(
                                    "rows",
                                    prepared.rows.len(),
                                    cx.processor(Self::render_rows),
                                )
                                .track_scroll(&self.scroll)
                                .one_way_scroll()
                                .flex_1()
                                .min_h_0(),
                            ),
                    ),
            )
            .child(
                div()
                    .absolute()
                    .top(px(31.))
                    .bottom_0()
                    .right_0()
                    .w(px(10.))
                    .child(scrollbar(
                        &self.scroll.0.borrow().base_handle,
                        &self.scrollbars.0,
                        Axis::Vertical,
                    )),
            )
            .child(scrollbar(
                &self.horizontal,
                &self.scrollbars.1,
                Axis::Horizontal,
            ))
            .into_any_element()
    }
}

/// Asks, then has helm uninstall the release, and says how that went.
fn uninstall_release(object: services_api::ObjectRef, window: &mut Window, cx: &mut App) {
    let cluster = AppState::get(cx)
        .contexts
        .read(cx)
        .label(&object.context, cx);
    let name = object.name.clone();
    overlays::confirm(
        format!("Uninstall {name}?"),
        format!(
            "helm removes everything the release installed in {} on {cluster}, runs the chart's \
             delete hooks, and forgets its history. Objects the chart marks to keep stay. It \
             can't be undone.",
            object.namespace
        ),
        "Uninstall",
        window,
        cx,
        move |_, cx| {
            let state = AppState::get(cx).clone();
            let answer = state.services.request(Request::HelmUninstall {
                object: object.clone(),
            });
            let name = name.clone();
            cx.spawn(async move |cx| {
                let (tone, title, body) = match answer.await {
                    Ok(_) => (
                        Tone::Good,
                        format!("Uninstalled {name}"),
                        "helm finished".into(),
                    ),
                    Err(error) => (
                        Tone::Error,
                        format!("Uninstall failed for {name}"),
                        error.message,
                    ),
                };
                state.notifications.update(cx, |notifications, cx| {
                    notifications.push(tone, title, body, cx)
                });
            })
            .detach();
        },
    );
}

fn can_edit(cx: &App) -> bool {
    AppState::get(cx).capabilities.read(cx).edit
}

/// Larger than the box in it, so that a near miss doesn't open the row instead.
fn tick_cell(id: &'static str, state: Selected) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .flex_none()
        .w(px(TICK_WIDTH))
        .h_full()
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .child(checkbox("box", state))
}

fn connecting(cx: &App) -> bool {
    let contexts = AppState::get(cx).contexts.read(cx);
    contexts.selected(cx).iter().any(|id| {
        contexts.kinds(id).is_empty()
            && !matches!(contexts.connection(id), services_api::Connection::Error(_))
    })
}

fn cell(column: &TableColumn) -> gpui::Div {
    let cell = div()
        .px(px(PADDING / 2. + 2.))
        .flex_none()
        .w(px(column.width))
        .min_w_0();
    if column.grows {
        cell.flex_grow(1.)
    } else {
        cell
    }
}

/// Fills in a cell. Styling the cell itself, rather than an element inside it, keeps the
/// number of layout nodes down: a tall window shows thousands of cells.
fn render_cell(
    cell: gpui::Div,
    entry: &Entry,
    column: &TableColumn,
    labels: &Labels,
) -> AnyElement {
    let row = &entry.row;
    let small = |cell: gpui::Div| cell.truncate().font_family(theme::MONO).text_size(px(12.));
    match &*column.name {
        "Name" => cell
            .truncate()
            .text_color(theme::accent())
            .child(SharedString::from(row.object.name.clone())),
        "Status" => status_label(cell, &row.status),
        "Pods" => match row.pods {
            Some((ready, wanted)) => cell.child(pods_bar(ready, wanted)),
            None => cell,
        },
        "Age" => small(cell)
            .text_color(theme::muted())
            .child(time::age(row.created)),
        "Type" | "Namespace" | "Cluster" => cell
            .truncate()
            .child(property(entry, &column.name, labels).into_owned()),
        name => small(cell)
            .when(column.numeric, |this| this.text_right())
            .child(entry.cell(name).to_string()),
    }
    .into_any_element()
}

fn prepare(
    entries: Vec<Entry>,
    extra: Vec<Column>,
    filters: &Filters,
    sort: &Sort,
    labels: Labels,
    workloads: bool,
) -> Prepared {
    let total = entries.len();
    let mut rows: Vec<_> = entries
        .into_iter()
        .filter(|entry| filters.matches(entry, &labels))
        .collect();

    // Compare keys worked out once rather than on every comparison.
    let numeric = extra
        .iter()
        .any(|column| column.numeric && column.name == *sort.column);
    let mut keys: HashMap<Arc<str>, SortKey> = rows
        .iter()
        .map(|entry| {
            (
                entry.row.uid.clone(),
                SortKey::new(entry, &sort.column, numeric, &labels),
            )
        })
        .collect();
    rows.sort_by(|a, b| {
        let order = match (keys.get(&a.row.uid), keys.get(&b.row.uid)) {
            (Some(a), Some(b)) => a.compare(b),
            _ => Ordering::Equal,
        };
        let order = if sort.descending {
            order.reverse()
        } else {
            order
        };
        // Ties stay put between updates.
        order
            .then_with(|| a.row.object.name.cmp(&b.row.object.name))
            .then_with(|| a.row.uid.cmp(&b.row.uid))
    });
    keys.clear();

    let columns = columns(&rows, extra, &labels, workloads);
    Prepared {
        rows,
        columns,
        total,
        labels,
    }
}

enum SortKey {
    Number(f64),
    Status(Tone, Arc<str>),
    Text(String),
}

impl SortKey {
    fn new(entry: &Entry, column: &str, numeric: bool, labels: &Labels) -> Self {
        let row = &entry.row;
        match column {
            // Oldest last, like the numbers on screen.
            "Age" => Self::Number(-(row.created as f64)),
            "Pods" => {
                let (ready, wanted) = row.pods.unwrap_or((0, 0));
                Self::Number(if wanted == 0 {
                    -1.
                } else {
                    f64::from(ready) / f64::from(wanted)
                })
            }
            "Status" => Self::Status(row.status.tone, row.status.text.clone()),
            _ if numeric => Self::Number(entry.cell(column).parse().unwrap_or(f64::MIN)),
            _ => Self::Text(property(entry, column, labels).to_lowercase()),
        }
    }

    fn compare(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Number(a), Self::Number(b)) => a.total_cmp(b),
            (Self::Status(a, at), Self::Status(b, bt)) => a.cmp(b).then_with(|| at.cmp(bt)),
            (Self::Text(a), Self::Text(b)) => a.cmp(b),
            _ => Ordering::Equal,
        }
    }
}

/// The columns worth showing for these rows, sized to what is in them.
fn columns(
    rows: &[Entry],
    extra: Vec<Column>,
    labels: &Labels,
    workloads: bool,
) -> Vec<TableColumn> {
    let any = |test: &dyn Fn(&Entry) -> bool| rows.iter().any(test);
    let width = |name: &str, least: f32, most: f32, character: f32| {
        let longest = rows
            .iter()
            .map(|entry| property(entry, name, labels).chars().count())
            .max()
            .unwrap_or(0)
            .max(name.len() + 2);
        (longest as f32 * character + PADDING + 6.).clamp(least, most)
    };
    let column = |name: &str, width: f32| TableColumn {
        name: name.to_string().into(),
        width,
        grows: false,
        numeric: false,
    };
    let mut columns = vec![TableColumn {
        grows: true,
        ..column("Name", width("Name", 200., 460., 7.4))
    }];
    if any(&|entry| !entry.row.status.text.is_empty()) {
        columns.push(column("Status", width("Status", 110., 240., 7.6) + 12.));
    }
    if workloads {
        columns.push(column("Type", 110.));
    }
    if any(&|entry| entry.row.pods.is_some()) {
        columns.push(column("Pods", 130.));
    }
    for extra in extra {
        let width = width(&extra.name, 70., 280., 7.6);
        columns.push(TableColumn {
            numeric: extra.numeric,
            ..column(&extra.name, width)
        });
    }
    if any(&|entry| !entry.row.object.namespace.is_empty()) {
        columns.push(column("Namespace", width("Namespace", 100., 220., 7.4)));
    }
    if labels.len() > 1 {
        columns.push(column("Cluster", width("Cluster", 100., 240., 7.4)));
    }
    columns.push(column("Age", 70.));
    columns
}

impl Focusable for ResourceTable {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Item for ResourceTable {
    fn is_list(&self) -> bool {
        true
    }

    fn title(&self, cx: &App) -> SharedString {
        nav::list_label(&self.key, &shell::kinds(cx)).into()
    }

    fn key(&self, _: &App) -> String {
        key(&self.key)
    }
}

impl Render for ResourceTable {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let prepared = self.prepared.clone();
        let contexts = AppState::get(cx).contexts.read(cx);
        let errors = self.list.read(cx).errors();
        let error = errors.first().map(|(context, error)| {
            let label = contexts.label(context, cx);
            let more = match errors.len() {
                1 => String::new(),
                count => format!(" (and {} more clusters)", count - 1),
            };
            banner(Tone::Error, format!("{label}: {error}{more}"))
        });
        let namespaces = &self.filter_bar.read(cx).filters().namespaces;
        let namespace: SharedString = match namespaces.len() {
            0 => "All namespaces".into(),
            1 => namespaces
                .iter()
                .map(|namespace| namespace.to_string())
                .collect::<String>()
                .into(),
            count => format!("{count} namespaces").into(),
        };
        let count = match prepared.rows.len() {
            1 => "1 item".to_string(),
            count => format!("{count} items"),
        };
        let toolbar = div()
            .flex_none()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .px_3()
            .py_2()
            .child(self.filter_bar.clone())
            .child(
                div()
                    .id("namespace")
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap_2()
                    .h(px(30.))
                    .px_2p5()
                    .rounded_md()
                    .border_1()
                    .border_color(theme::border())
                    .bg(theme::panel())
                    .cursor_pointer()
                    .hover(|this| this.border_color(theme::faint()))
                    .child(div().max_w(px(180.)).truncate().child(namespace))
                    .child(Icon::new(IconName::Chevron).size(10.).open(true))
                    .on_click(cx.listener(Self::pick_namespace)),
            )
            .child(match self.render_create(cx) {
                Some(create) => div()
                    .flex_none()
                    .debug_selector(|| "create object".into())
                    .child(create)
                    .into_any_element(),
                None => div()
                    .flex_none()
                    .min_w(px(64.))
                    .text_size(px(12.))
                    .text_color(theme::muted())
                    .child(count)
                    .into_any_element(),
            });
        // Below the rows, which would otherwise move from under the mouse between two clicks.
        let selection = (!self.marks.is_empty() || self.deleting).then(|| {
            let label = if self.deleting {
                "Deleting…"
            } else {
                "Delete…"
            };
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap_2()
                .px_3()
                .py_1p5()
                .bg(theme::panel())
                .border_t_1()
                .border_color(theme::border())
                .debug_selector(|| "selection".into())
                .child(div().flex_1().min_w_0().truncate().child(format!(
                    "{} of {} selected",
                    self.marks.len(),
                    prepared.rows.len()
                )))
                .child(Button::new("clear", "Clear").on_click(
                    cx.listener(|this, _, _, cx| {
                        this.change_marks(cx, |marks, _, _| marks.clear())
                    }),
                ))
                .child(
                    Button::new("delete", label)
                        .icon(IconName::Trash)
                        .danger()
                        .busy(self.deleting)
                        .on_click(
                            cx.listener(|this, _, window, cx| this.delete_marked(window, cx)),
                        ),
                )
        });
        let delete_error = self
            .delete_error
            .clone()
            .filter(|_| !self.marks.is_empty())
            .map(|error| banner(Tone::Error, error));
        let body = self.render_body(&prepared, cx);
        div()
            .size_full()
            .flex()
            .flex_col()
            .key_context("Table")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.step(true, false, cx)))
            .on_action(cx.listener(|this, _: &SelectPrevious, _, cx| this.step(false, false, cx)))
            .on_action(cx.listener(|this, _: &MarkNext, _, cx| this.step(true, true, cx)))
            .on_action(cx.listener(|this, _: &MarkPrevious, _, cx| this.step(false, true, cx)))
            .on_action(cx.listener(|this, _: &ToggleMark, _, cx| {
                this.change_marks(cx, |marks, _, selected| {
                    if let Some(uid) = selected {
                        marks.toggle(uid);
                    }
                })
            }))
            .on_action(cx.listener(|this, _: &MarkAll, _, cx| {
                this.change_marks(cx, |marks, rows, _| {
                    if marks.state(rows) != Selected::All {
                        marks.toggle_all(rows);
                    }
                })
            }))
            .on_action(cx.listener(|this, _: &ClearMarks, _, cx| {
                this.change_marks(cx, |marks, _, _| marks.clear())
            }))
            .on_action(
                cx.listener(|this, _: &DeleteMarked, window, cx| this.delete_marked(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &OpenSelected, window, cx| this.open_selected(window, cx)),
            )
            .on_action(cx.listener(|this, _: &FocusFilter, window, cx| {
                window.focus(&this.filter_bar.focus_handle(cx), cx)
            }))
            .on_action(cx.listener(|this, _: &editor::Escape, window, cx| {
                window.focus(&this.focus_handle, cx)
            }))
            .child(toolbar)
            .children(error)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .border_t_1()
                    .border_color(theme::border())
                    .child(body),
            )
            .children(delete_error)
            .children(selection)
    }
}

pub(crate) fn bind_keys(cx: &mut App) {
    // Not while typing in the filter, which is inside the table.
    editor::bind(
        cx,
        Some("Table && !Editor"),
        vec![
            ("down", Box::new(SelectNext)),
            ("up", Box::new(SelectPrevious)),
            ("j", Box::new(SelectNext)),
            ("k", Box::new(SelectPrevious)),
            ("enter", Box::new(OpenSelected)),
            ("/", Box::new(FocusFilter)),
            ("space", Box::new(ToggleMark)),
            ("shift-down", Box::new(MarkNext)),
            ("shift-up", Box::new(MarkPrevious)),
            ("secondary-a", Box::new(MarkAll)),
            ("escape", Box::new(ClearMarks)),
            ("delete", Box::new(DeleteMarked)),
            ("secondary-backspace", Box::new(DeleteMarked)),
        ],
    );
    editor::bind(
        cx,
        Some("Table"),
        vec![("secondary-f", Box::new(FocusFilter))],
    );
}

#[cfg(test)]
mod tests {
    use services_api::{ContextId, KindId, ObjectRef, Row, Status};

    use super::*;
    use crate::views::filter_bar::Filter;

    fn entry(name: &str, namespace: &str, status: Status, restarts: &str, system: bool) -> Entry {
        Entry {
            row: Arc::new(Row {
                uid: name.into(),
                object: ObjectRef {
                    context: ContextId::from("a"),
                    kind: KindId::new("", "v1", "pods"),
                    kind_name: "Pod".into(),
                    namespace: namespace.into(),
                    name: name.into(),
                },
                status,
                created: 0,
                pods: None,
                system,
                cells: vec![restarts.into()],
            }),
            columns: vec![Column::number("Restarts")].into(),
        }
    }

    fn names(filters: &Filters, sort: &str, descending: bool) -> Vec<String> {
        let entries = vec![
            entry(
                "web-10",
                "shop",
                Status::new(Tone::Good, "Running"),
                "10",
                false,
            ),
            entry(
                "api-9",
                "shop",
                Status::new(Tone::Error, "CrashLoopBackOff"),
                "9",
                false,
            ),
            entry(
                "dns-100",
                "kube-system",
                Status::new(Tone::Good, "Running"),
                "100",
                true,
            ),
        ];
        let sort = Sort {
            column: sort.to_string().into(),
            descending,
        };
        let columns = vec![Column::number("Restarts")];
        let prepared = prepare(entries, columns, filters, &sort, Labels::new(), false);
        prepared
            .rows
            .iter()
            .map(|entry| entry.row.object.name.to_string())
            .collect()
    }

    #[test]
    fn filters_and_sorts() {
        let mut filters = Filters::default();
        assert_eq!(names(&filters, "Name", false), ["api-9", "web-10"]);
        filters.chips[0].enabled = false;
        assert_eq!(
            names(&filters, "Restarts", true),
            ["dns-100", "web-10", "api-9"]
        );
        assert_eq!(
            names(&filters, "Status", false),
            ["api-9", "dns-100", "web-10"]
        );
        filters.chips.push(Filter::new("Status", "running"));
        filters.text = "WEB".into();
        assert_eq!(names(&filters, "Name", false), ["web-10"]);
        filters.text.clear();
        filters.namespaces = BTreeSet::from(["kube-system".into()]);
        assert_eq!(names(&filters, "Name", false), ["dns-100"]);
        filters.namespaces.insert("shop".into());
        assert_eq!(names(&filters, "Name", false), ["dns-100", "web-10"]);
    }
}
