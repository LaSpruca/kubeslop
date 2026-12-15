use std::{
    cmp::Ordering,
    collections::{BTreeSet, HashMap},
    ops::Range,
    rc::Rc,
    sync::Arc,
};

use gpui::{
    AnyElement, App, Axis, ClipboardItem, Context, Entity, FocusHandle, Focusable, IntoElement,
    MouseButton, ParentElement, Pixels, Render, ScrollHandle, ScrollStrategy, SharedString, Styled,
    Task, UniformListScrollHandle, Window, actions, div, point, prelude::*, px, uniform_list,
};
use services_api::{Column, Tone};

use super::filter_bar::{FilterBar, Filters, FiltersChanged, Labels, labels, property};
use crate::{
    assets::IconName,
    components::{
        Icon, MenuItem, OneWayScroll as _, ScrollbarState, banner, empty, pods_bar, scrollbar,
        spinner, status_label,
    },
    nav, overlays,
    picker::{Picker, PickerItem},
    shell,
    stores::{
        AppState,
        resources::{Entry, ListKey, ResourceList},
    },
    theme, time,
    workspace::pane::Item,
};

actions!(
    table,
    [SelectNext, SelectPrevious, OpenSelected, FocusFilter]
);

const ROW_HEIGHT: f32 = 30.;
const PADDING: f32 = 12.;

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
    selected: Option<Arc<str>>,
    focus_handle: FocusHandle,
    scroll: UniformListScrollHandle,
    horizontal: ScrollHandle,
    scrollbars: (ScrollbarState, ScrollbarState),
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
        cx.observe(&list, |this, _, cx| this.prepare(cx)).detach();
        cx.observe(&state.contexts, |this, _, cx| this.prepare(cx))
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
            selected: None,
            focus_handle: cx.focus_handle(),
            scroll: UniformListScrollHandle::new(),
            horizontal: ScrollHandle::new(),
            scrollbars: Default::default(),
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

    fn step(&mut self, forward: bool, cx: &mut Context<Self>) {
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
        self.selected = Some(rows[next].row.uid.clone());
        self.scroll.scroll_to_item(next, ScrollStrategy::Nearest);
        cx.notify();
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
        if !object.namespace.is_empty() {
            let bar = self.filter_bar.clone();
            let namespace = object.namespace.clone();
            let label = format!("Only show {namespace}");
            items.push(MenuItem::new(label, IconName::Search, move |_, cx| {
                let only = BTreeSet::from([namespace.clone()]);
                bar.update(cx, |bar, cx| bar.set_namespaces(only, cx))
            }));
        }
        overlays::show_menu(items, position, window, cx);
        cx.notify();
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
                    .when(selected, |this| this.bg(theme::selected()))
                    .hover(|this| {
                        this.bg(if selected {
                            theme::selected()
                        } else {
                            theme::hover()
                        })
                    })
                    .cursor_pointer()
                    .debug_selector(|| format!("row {}", entry.row.object.name))
                    .children(
                        prepared.columns.iter().map(|column| {
                            render_cell(cell(column), &entry, column, &prepared.labels)
                        }),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.selected = Some(uid.clone());
                        cx.notify();
                        shell::show_object_beside(cx.entity_id(), object.clone(), window, cx);
                    }))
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
            .child(
                div()
                    .flex_none()
                    .min_w(px(64.))
                    .text_size(px(12.))
                    .text_color(theme::muted())
                    .child(count),
            );
        let body = self.render_body(&prepared, cx);
        div()
            .size_full()
            .flex()
            .flex_col()
            .key_context("Table")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.step(true, cx)))
            .on_action(cx.listener(|this, _: &SelectPrevious, _, cx| this.step(false, cx)))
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
