use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Arc,
};

use editor::{Editor, EditorEvent};
use gpui::{
    App, Context, Entity, EventEmitter, FocusHandle, Focusable, IntoElement, ParentElement, Render,
    SharedString, Styled, Window, deferred, div, prelude::*, px,
};
use services_api::ContextId;

use crate::{
    assets::IconName,
    components::{Icon, popover, section_title, tooltip},
    stores::{
        AppState,
        resources::{Entry, ResourceList},
    },
    theme,
};

pub const SYSTEM: &str = "Is system object";
const SUGGESTED_VALUES: usize = 12;
const SUGGESTED_NAMES: usize = 6;

/// A property that must have a value. Switched off, it stays as a reminder but hides nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Filter {
    pub property: SharedString,
    pub value: SharedString,
    pub enabled: bool,
}

impl Filter {
    pub fn new(property: &str, value: &str) -> Self {
        Self {
            property: property.to_string().into(),
            value: value.to_string().into(),
            enabled: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Filters {
    pub chips: Vec<Filter>,
    pub text: String,
    /// The namespaces to show; none chosen means every namespace.
    pub namespaces: BTreeSet<Arc<str>>,
}

impl Default for Filters {
    fn default() -> Self {
        Self {
            chips: vec![Filter::new(SYSTEM, "False")],
            text: String::new(),
            namespaces: BTreeSet::new(),
        }
    }
}

pub type Labels = HashMap<ContextId, String>;

/// What a filter or a sort sees for a property of a row.
pub fn property<'a>(entry: &'a Entry, name: &str, labels: &'a Labels) -> Cow<'a, str> {
    let row = &entry.row;
    match name {
        "Name" => Cow::Borrowed(&row.object.name),
        "Status" => Cow::Borrowed(&row.status.text),
        "Type" => Cow::Borrowed(&row.object.kind_name),
        "Namespace" => Cow::Borrowed(&row.object.namespace),
        "Cluster" => Cow::Borrowed(labels.get(&row.object.context).map_or("", String::as_str)),
        SYSTEM => Cow::Borrowed(if row.system { "True" } else { "False" }),
        _ => Cow::Borrowed(entry.cell(name)),
    }
}

impl Filters {
    pub fn matches(&self, entry: &Entry, labels: &Labels) -> bool {
        let text = self.text.trim().to_lowercase();
        let namespace = &entry.row.object.namespace;
        // Cluster-scoped objects aren't in any namespace, so the choice doesn't apply.
        (self.namespaces.is_empty() || namespace.is_empty() || self.namespaces.contains(namespace))
            && self.chips.iter().filter(|chip| chip.enabled).all(|chip| {
                property(entry, &chip.property, labels).eq_ignore_ascii_case(&chip.value)
            })
            && (text.is_empty() || entry.row.object.name.to_lowercase().contains(&text))
    }

    /// The filters that still mean something for another kind.
    pub fn carried_over(&self) -> Self {
        Self {
            chips: self
                .chips
                .iter()
                .filter(|chip| [SYSTEM, "Cluster"].contains(&&*chip.property))
                .cloned()
                .collect(),
            text: String::new(),
            namespaces: self.namespaces.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Suggestion {
    Name(SharedString),
    Property(SharedString),
    Value {
        property: SharedString,
        value: SharedString,
        count: usize,
    },
}

impl Suggestion {
    fn heading(&self) -> &'static str {
        match self {
            Self::Name(_) => "Matching names",
            Self::Property(_) => "Filter by property",
            Self::Value { .. } => "Values",
        }
    }
}

/// The search field with its filters and suggestions.
pub struct FilterBar {
    filters: Filters,
    input: Entity<Editor>,
    list: Entity<ResourceList>,
    /// Properties besides the built-in ones.
    suggestions: Vec<Suggestion>,
    selected: Option<usize>,
    open: bool,
}

pub struct FiltersChanged;

impl EventEmitter<FiltersChanged> for FilterBar {}

impl Focusable for FilterBar {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }
}

impl FilterBar {
    pub fn new(
        list: Entity<ResourceList>,
        filters: Filters,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = editor::text_field("Filter by name or property…", window, cx);
        cx.subscribe(&input, |this, _, event, cx| match event {
            EditorEvent::Edited => this.edited(cx),
            EditorEvent::Focused => {
                this.open = true;
                this.suggest(cx);
            }
            EditorEvent::Blurred => {
                this.open = false;
                cx.notify();
            }
            EditorEvent::SelectionChanged => {}
        })
        .detach();
        Self {
            filters,
            input,
            list,
            suggestions: Vec::new(),
            selected: None,
            open: false,
        }
    }

    pub fn filters(&self) -> &Filters {
        &self.filters
    }

    pub fn set_filters(&mut self, filters: Filters, cx: &mut Context<Self>) {
        self.filters = filters;
        self.changed(cx);
    }

    pub fn set_namespaces(&mut self, namespaces: BTreeSet<Arc<str>>, cx: &mut Context<Self>) {
        self.filters.namespaces = namespaces;
        self.changed(cx);
    }

    /// Adds the namespace to those shown, or takes it away.
    pub fn toggle_namespace(&mut self, namespace: Arc<str>, cx: &mut Context<Self>) {
        if !self.filters.namespaces.remove(&namespace) {
            self.filters.namespaces.insert(namespace);
        }
        self.changed(cx);
    }

    fn changed(&mut self, cx: &mut Context<Self>) {
        cx.emit(FiltersChanged);
        cx.notify();
    }

    /// "status:upd" is the start of a property filter rather than part of a name.
    fn typed_property(&self, text: &str, cx: &App) -> Option<(SharedString, String)> {
        let (name, rest) = text.split_once(':')?;
        let property = self
            .properties(cx)
            .into_iter()
            .find(|property| property.eq_ignore_ascii_case(name.trim()))?;
        Some((property, rest.trim().to_lowercase()))
    }

    fn properties(&self, cx: &App) -> Vec<SharedString> {
        let list = self.list.read(cx);
        let mut properties: Vec<SharedString> = vec!["Status".into(), "Type".into()];
        properties.extend(
            list.columns()
                .into_iter()
                .map(|column| SharedString::from(column.name)),
        );
        properties.extend(["Namespace", "Cluster", SYSTEM].map(SharedString::from));
        let mut seen = BTreeSet::new();
        properties.retain(|property| seen.insert(property.clone()));
        properties
    }

    fn edited(&mut self, cx: &mut Context<Self>) {
        let text = self.input.read(cx).text();
        self.open = true;
        let name = if self.typed_property(&text, cx).is_some() {
            String::new()
        } else {
            text
        };
        if name != self.filters.text {
            self.filters.text = name;
            self.changed(cx);
        }
        self.suggest(cx);
    }

    fn suggest(&mut self, cx: &mut Context<Self>) {
        let text = self.input.read(cx).text();
        let labels = labels(cx);
        let entries = self.list.read(cx).entries();
        self.suggestions = if let Some((name, rest)) = self.typed_property(&text, cx) {
            let mut counts: BTreeMap<String, usize> = BTreeMap::new();
            for entry in &entries {
                let value = property(entry, &name, &labels);
                if !value.is_empty() && value.to_lowercase().contains(&rest) {
                    *counts.entry(value.into_owned()).or_default() += 1;
                }
            }
            counts
                .into_iter()
                .take(SUGGESTED_VALUES)
                .map(|(value, count)| Suggestion::Value {
                    property: name.clone(),
                    value: value.into(),
                    count,
                })
                .collect()
        } else {
            let text = text.trim().to_lowercase();
            let mut names = BTreeSet::new();
            if !text.is_empty() {
                for entry in &entries {
                    let name = &entry.row.object.name;
                    if name.to_lowercase().contains(&text) && **name != *text {
                        names.insert(name.clone());
                    }
                }
            }
            let names = names
                .into_iter()
                .take(SUGGESTED_NAMES)
                .map(|name| Suggestion::Name(name.to_string().into()));
            let properties = self
                .properties(cx)
                .into_iter()
                .filter(|property| property.to_lowercase().contains(&text))
                .filter(|name| {
                    entries
                        .iter()
                        .any(|entry| !property(entry, name, &labels).is_empty())
                })
                .map(Suggestion::Property);
            names.chain(properties).collect()
        };
        self.selected = None;
        cx.notify();
    }

    fn step(&mut self, forward: bool, cx: &mut Context<Self>) {
        let count = self.suggestions.len();
        if !self.open {
            self.open = true;
            self.suggest(cx);
        } else if count > 0 {
            self.selected = Some(match (self.selected, forward) {
                (None, true) => 0,
                (None, false) => count - 1,
                (Some(index), true) => (index + 1) % count,
                (Some(index), false) => (index + count - 1) % count,
            });
            cx.notify();
        }
    }

    fn accept(&mut self, index: usize, cx: &mut Context<Self>) {
        match self.suggestions.get(index).cloned() {
            Some(Suggestion::Name(name)) => {
                self.input.update(cx, |input, cx| input.set_text(&name, cx));
                self.open = false;
            }
            Some(Suggestion::Property(property)) => {
                self.input
                    .update(cx, |input, cx| input.set_text(&format!("{property}: "), cx));
            }
            Some(Suggestion::Value {
                property, value, ..
            }) => {
                // One value per property; another one would match nothing.
                self.filters.chips.retain(|chip| chip.property != property);
                self.filters.chips.push(Filter {
                    property,
                    value,
                    enabled: true,
                });
                self.input.update(cx, |input, cx| input.set_text("", cx));
                self.changed(cx);
            }
            None => {}
        }
        cx.notify();
    }

    fn enter(&mut self, cx: &mut Context<Self>) {
        let typed_value = matches!(self.suggestions.first(), Some(Suggestion::Value { .. }));
        match self.selected {
            Some(index) => self.accept(index, cx),
            None if typed_value => self.accept(0, cx),
            None => {
                self.open = false;
                cx.notify();
            }
        }
    }

    fn escape(&mut self, cx: &mut Context<Self>) {
        if self.open && !self.suggestions.is_empty() {
            self.open = false;
            cx.notify();
        } else {
            cx.propagate();
        }
    }

    fn render_chip(
        &self,
        index: usize,
        chip: &Filter,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        div()
            .id(("chip", index))
            .flex_none()
            .flex()
            .items_center()
            .gap_1p5()
            .pl_2()
            .pr_1p5()
            .h(px(21.))
            .rounded_full()
            .bg(theme::raised())
            .border_1()
            .border_color(theme::border())
            .text_size(px(12.))
            .cursor_pointer()
            .when(!chip.enabled, |this| this.opacity(0.5).line_through())
            .tooltip(tooltip(if chip.enabled {
                "Click to switch off"
            } else {
                "Click to switch on"
            }))
            .child(format!("{}:", chip.property))
            .child(div().text_color(theme::accent()).child(chip.value.clone()))
            .on_click(cx.listener(move |this, _, _, cx| {
                if let Some(chip) = this.filters.chips.get_mut(index) {
                    chip.enabled = !chip.enabled;
                    this.changed(cx);
                }
            }))
            .child(
                div()
                    .id("remove")
                    .child(Icon::new(IconName::Close).size(11.).color(theme::faint()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        if index < this.filters.chips.len() {
                            this.filters.chips.remove(index);
                            this.changed(cx);
                        }
                    })),
            )
    }

    fn render_suggestions(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let mut panel = popover()
            .id("suggestions")
            .absolute()
            .top(px(34.))
            .left_0()
            .w(px(400.))
            .max_h(px(340.))
            .overflow_y_scroll()
            .restrict_scroll_to_axis()
            .p_1();
        let mut heading = "";
        for (index, suggestion) in self.suggestions.iter().enumerate() {
            if suggestion.heading() != heading {
                heading = suggestion.heading();
                panel = panel.child(section_title(heading).px_2().pt_1p5().pb_0p5());
            }
            let (text, hint) = match suggestion {
                Suggestion::Name(name) => (div().truncate().child(name.clone()), "name".into()),
                Suggestion::Property(name) => (
                    div().text_color(theme::accent()).child(format!("{name}:")),
                    "property".into(),
                ),
                Suggestion::Value {
                    property,
                    value,
                    count,
                } => (
                    div()
                        .min_w_0()
                        .flex()
                        .gap_1p5()
                        .child(
                            div()
                                .flex_none()
                                .text_color(theme::accent())
                                .child(format!("{property}:")),
                        )
                        .child(div().truncate().child(value.clone())),
                    count.to_string(),
                ),
            };
            panel = panel.child(
                div()
                    .id(index)
                    .flex()
                    .items_center()
                    .gap_3()
                    .px_2()
                    .h(px(26.))
                    .rounded_sm()
                    .cursor_pointer()
                    .when(self.selected == Some(index), |this| {
                        this.bg(theme::selected())
                    })
                    .hover(|this| this.bg(theme::selected()))
                    .child(text)
                    .child(
                        div()
                            .ml_auto()
                            .flex_none()
                            .text_size(px(12.))
                            .text_color(theme::faint())
                            .child(hint),
                    )
                    // On press, before the field loses focus and the list closes.
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            window.prevent_default();
                            cx.stop_propagation();
                            this.accept(index, cx);
                        }),
                    ),
            );
        }
        deferred(panel).with_priority(1)
    }
}

pub fn labels(cx: &App) -> Labels {
    let contexts = AppState::get(cx).contexts.read(cx);
    contexts
        .selected(cx)
        .into_iter()
        .map(|id| {
            let label = contexts.label(&id, cx);
            (id, label)
        })
        .collect()
}

impl Render for FilterBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focused = self.input.focus_handle(cx).is_focused(window);
        let chips: Vec<_> = self
            .filters
            .chips
            .iter()
            .enumerate()
            .map(|(index, chip)| self.render_chip(index, chip, cx))
            .collect();
        let suggestions =
            (self.open && !self.suggestions.is_empty()).then(|| self.render_suggestions(cx));
        div()
            .relative()
            .flex_1()
            .min_w(px(260.))
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1p5()
            .px_2()
            .py(px(3.))
            .min_h(px(30.))
            .rounded_md()
            .border_1()
            .border_color(if focused {
                theme::accent()
            } else {
                theme::border()
            })
            .bg(theme::panel())
            .on_action(cx.listener(|this, _: &editor::MoveDown, _, cx| this.step(true, cx)))
            .on_action(cx.listener(|this, _: &editor::MoveUp, _, cx| this.step(false, cx)))
            .on_action(cx.listener(|this, _: &editor::Newline, _, cx| this.enter(cx)))
            .on_action(cx.listener(|this, _: &editor::Escape, _, cx| this.escape(cx)))
            .capture_action(cx.listener(|this, _: &editor::Backspace, _, cx| {
                if this.input.read(cx).is_empty() && this.filters.chips.pop().is_some() {
                    this.changed(cx);
                }
            }))
            .child(Icon::new(IconName::Search).size(13.).color(theme::faint()))
            .children(chips)
            .child(
                div()
                    .debug_selector(|| "filter input".into())
                    .flex_1()
                    .min_w(px(120.))
                    .child(self.input.clone()),
            )
            .children(suggestions)
    }
}
