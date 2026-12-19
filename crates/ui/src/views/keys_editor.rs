//! The keys of a ConfigMap or Secret, each edited as a file of its own: a list to pick from,
//! filter, add to and remove from, beside an editor for the chosen value that knows what kind of
//! file it holds. Used for objects in the cluster and for ones being written.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    time::Duration,
};

use editor::{Diagnostic, Editor, EditorEvent, Language, Severity};
use gpui::{
    App, Context, DragMoveEvent, Entity, FocusHandle, Focusable, IntoElement, ParentElement,
    Render, ScrollHandle, SharedString, Styled, Task, Window, div, point, prelude::*, px,
};
use services_api::Tone;

use crate::{
    assets::IconName,
    components::{
        Button, Icon, IconButton, MenuItem, NoPreview, ScrollbarState, banner, empty, scrollbar,
    },
    config_data::{DataEntry, DataValue, key_problem, size_text},
    overlays,
    schema::structural_problems,
    stores::AppState,
    theme,
};

const LIST_WIDTH: f32 = 240.;
const NARROWEST_LIST: f32 = 140.;

/// Carried while the divider beside the list of keys is dragged.
struct ListDrag;

/// How wide the list of keys is, as the user left it. The same everywhere, and remembered.
fn list_width(cx: &App) -> f32 {
    let settings = AppState::get(cx).settings.read(cx);
    settings.get().data_keys_width.unwrap_or(LIST_WIDTH)
}

fn set_list_width(width: Option<f32>, cx: &mut App) {
    let settings = AppState::get(cx).settings.clone();
    settings.update(cx, |settings, cx| {
        settings.update(cx, |settings| settings.data_keys_width = width)
    });
}

pub struct KeysEditor {
    /// What the keys belong to, such as "Secret", for messages.
    kind_name: SharedString,
    /// The keys as stored, which rows are compared with to show what changed.
    base: Vec<DataEntry>,
    show_changes: bool,
    can_edit: bool,
    entries: Vec<Entry>,
    selected: Option<usize>,
    next_id: usize,
    name_field: Entity<Editor>,
    key_filter: Entity<Editor>,
    /// What the filter holds, in lower case.
    needle: String,
    list_scroll: ScrollHandle,
    list_bar: ScrollbarState,
    check: Option<Task<()>>,
    focus_handle: FocusHandle,
}

struct Entry {
    /// Stays the same through renames, for telling rows apart.
    id: usize,
    key: String,
    value: EntryValue,
    language: Language,
    /// Picked by hand, so renaming doesn't change it.
    chosen: bool,
}

enum EntryValue {
    /// The editor is made when the key is first shown.
    Text {
        text: String,
        editor: Option<Entity<Editor>>,
    },
    Binary {
        encoded: String,
        size: usize,
    },
}

impl Entry {
    fn text(&self, cx: &App) -> Option<String> {
        match &self.value {
            EntryValue::Text {
                editor: Some(editor),
                ..
            } => Some(editor.read(cx).text()),
            EntryValue::Text { text, .. } => Some(text.clone()),
            EntryValue::Binary { .. } => None,
        }
    }

    /// Whether the value is `value`, compared without copying it.
    fn holds(&self, value: &DataValue, cx: &App) -> bool {
        match (&self.value, value) {
            (
                EntryValue::Text {
                    editor: Some(editor),
                    ..
                },
                DataValue::Text(base),
            ) => editor.read(cx).text_is(base),
            (EntryValue::Text { text, .. }, DataValue::Text(base)) => text == base,
            (
                EntryValue::Binary { encoded, size },
                DataValue::Binary {
                    encoded: base,
                    size: base_size,
                },
            ) => encoded == base && size == base_size,
            _ => false,
        }
    }

    fn data(&self, cx: &App) -> DataEntry {
        let value = match &self.value {
            EntryValue::Binary { encoded, size } => DataValue::Binary {
                encoded: encoded.clone(),
                size: *size,
            },
            EntryValue::Text { .. } => DataValue::Text(self.text(cx).unwrap_or_default()),
        };
        DataEntry {
            key: self.key.clone(),
            value,
        }
    }
}

impl KeysEditor {
    /// `base` is what the keys were before any editing; with `show_changes`, rows that differ
    /// from it are marked.
    pub fn new(
        kind_name: impl Into<SharedString>,
        entries: Vec<DataEntry>,
        base: Vec<DataEntry>,
        show_changes: bool,
        can_edit: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let name_field = cx.new(|cx| {
            let mut field = Editor::single_line("Name of the key", window, cx);
            field.set_read_only(!can_edit, cx);
            field
        });
        // The width is shared by every list of keys, and reset by a double click on the divider.
        let mut width = list_width(cx);
        let settings = AppState::get(cx).settings.clone();
        cx.observe(&settings, move |_, _, cx| {
            let now = list_width(cx);
            if now != width {
                width = now;
                cx.notify();
            }
        })
        .detach();
        cx.subscribe(&name_field, |this, field, event, cx| {
            if *event == EditorEvent::Edited {
                let name = field.read(cx).text();
                this.rename_selected(name, cx);
            }
        })
        .detach();
        let key_filter = editor::text_field("Filter keys…", window, cx);
        cx.subscribe(&key_filter, |this, filter, event, cx| {
            if *event == EditorEvent::Edited {
                this.needle = filter.read(cx).text().to_lowercase();
                cx.notify();
            }
        })
        .detach();
        let mut keys = Self {
            kind_name: kind_name.into(),
            base,
            show_changes,
            can_edit,
            entries: Vec::new(),
            selected: None,
            next_id: 0,
            name_field,
            key_filter,
            needle: String::new(),
            list_scroll: ScrollHandle::new(),
            list_bar: ScrollbarState::default(),
            check: None,
            focus_handle: cx.focus_handle(),
        };
        keys.load(entries, true, cx);
        keys
    }

    /// Shows `entries` in place of what is there, keeping the same key selected where it still
    /// exists. With `keep_choices`, languages picked by hand outlast the change.
    pub fn load(&mut self, entries: Vec<DataEntry>, keep_choices: bool, cx: &mut Context<Self>) {
        let selected = self
            .selected
            .and_then(|index| self.entries.get(index))
            .map(|entry| entry.key.clone());
        let previous = std::mem::take(&mut self.entries);
        for data in entries {
            let chosen = previous
                .iter()
                .filter(|_| keep_choices)
                .find(|entry| entry.key == data.key && entry.chosen)
                .map(|entry| entry.language);
            let entry = self.entry(data, chosen);
            self.entries.push(entry);
        }
        self.selected = selected
            .and_then(|key| self.entries.iter().position(|entry| entry.key == key))
            .or((!self.entries.is_empty()).then_some(0));
        self.show_selected_name(cx);
        cx.notify();
    }

    pub fn set_base(&mut self, base: Vec<DataEntry>, cx: &mut Context<Self>) {
        self.base = base;
        cx.notify();
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Whether the keys differ from `base`, in any order.
    ///
    /// Runs on every redraw, as tabs show unsaved changes, so it compares in place rather than
    /// copying the values out.
    pub fn differs_from(&self, base: &[DataEntry], cx: &App) -> bool {
        let base: HashMap<&str, &DataValue> = base
            .iter()
            .map(|entry| (entry.key.as_str(), &entry.value))
            .collect();
        if base.len() != self.entries.len() {
            return true;
        }
        let mut seen = HashSet::with_capacity(self.entries.len());
        // A key written twice is a change, even if both copies match.
        !self.entries.iter().all(|entry| {
            seen.insert(entry.key.as_str())
                && base
                    .get(entry.key.as_str())
                    .is_some_and(|value| entry.holds(value, cx))
        })
    }

    /// Shows `key` and returns the editor for its value, if it is text.
    pub fn select_key(
        &mut self,
        key: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<Editor>> {
        let index = self.entries.iter().position(|entry| entry.key == key)?;
        self.select(index, window, cx);
        self.ensure_editor(index, window, cx)
    }

    #[cfg(test)]
    pub fn language_of(&self, key: &str) -> Option<Language> {
        let entry = self.entries.iter().find(|entry| entry.key == key)?;
        Some(entry.language)
    }

    fn entry(&mut self, data: DataEntry, chosen: Option<Language>) -> Entry {
        self.next_id += 1;
        let (value, detected) = match data.value {
            DataValue::Text(text) => {
                let detected = Language::detect(&data.key, &text);
                let value = EntryValue::Text { text, editor: None };
                (value, detected)
            }
            DataValue::Binary { encoded, size } => {
                (EntryValue::Binary { encoded, size }, Language::PlainText)
            }
        };
        Entry {
            id: self.next_id,
            key: data.key,
            value,
            language: chosen.unwrap_or(detected),
            chosen: chosen.is_some(),
        }
    }

    fn show_selected_name(&mut self, cx: &mut Context<Self>) {
        let name = self
            .selected
            .and_then(|index| self.entries.get(index))
            .map(|entry| entry.key.clone())
            .unwrap_or_default();
        self.name_field.update(cx, |field, cx| {
            if field.text() != name {
                field.set_text(&name, cx);
            }
        });
    }

    fn select(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.entries.len() {
            return;
        }
        self.selected = Some(index);
        self.show_selected_name(cx);
        if let Some(editor) = self.ensure_editor(index, window, cx) {
            window.focus(&editor.focus_handle(cx), cx);
        }
        self.check_soon(cx);
        cx.notify();
    }

    fn ensure_editor(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<Editor>> {
        let can_edit = self.can_edit;
        let entry = self.entries.get_mut(index)?;
        let language = entry.language;
        let EntryValue::Text { text, editor } = &mut entry.value else {
            return None;
        };
        if let Some(editor) = editor {
            return Some(editor.clone());
        }
        let created = cx.new(|cx| {
            let mut editor = Editor::code(text, language, window, cx);
            editor.set_read_only(!can_edit, cx);
            editor
        });
        let id = entry.id;
        cx.subscribe(&created, move |this, editor, event, cx| {
            if *event == EditorEvent::Edited {
                this.edited(id, &editor, cx);
            }
        })
        .detach();
        *editor = Some(created.clone());
        Some(created)
    }

    fn edited(&mut self, id: usize, editor: &Entity<Editor>, cx: &mut Context<Self>) {
        let Some(entry) = self.entries.iter_mut().find(|entry| entry.id == id) else {
            return;
        };
        // A new key often starts empty; once there is something to go on, guess again.
        if !entry.chosen && entry.language == Language::PlainText {
            let detected = Language::detect(&entry.key, &editor.read(cx).text());
            if detected != entry.language {
                entry.language = detected;
                editor.update(cx, |editor, cx| editor.set_language(detected, cx));
            }
        }
        self.check_soon(cx);
        cx.notify();
    }

    fn rename_selected(&mut self, name: String, cx: &mut Context<Self>) {
        let Some(entry) = self.selected.and_then(|index| self.entries.get_mut(index)) else {
            return;
        };
        if entry.key == name {
            return;
        }
        entry.key = name;
        if !entry.chosen
            && let Some(text) = entry.text(cx)
        {
            let detected = Language::detect(&entry.key, &text);
            set_language(entry, detected, false, cx);
        }
        self.check_soon(cx);
        cx.notify();
    }

    fn choose_language(&mut self, id: usize, language: Option<Language>, cx: &mut Context<Self>) {
        let Some(entry) = self.entries.iter_mut().find(|entry| entry.id == id) else {
            return;
        };
        let language = language
            .unwrap_or_else(|| Language::detect(&entry.key, &entry.text(cx).unwrap_or_default()));
        let chosen = language != Language::detect(&entry.key, &entry.text(cx).unwrap_or_default());
        set_language(entry, language, chosen, cx);
        self.check_soon(cx);
        cx.notify();
    }

    /// Whether the filter lets a key through. One still being named always shows, so it doesn't
    /// vanish as soon as it is added.
    fn shown(&self, entry: &Entry) -> bool {
        entry.key.is_empty() || entry.key.to_lowercase().contains(&self.needle)
    }

    fn clear_filter(&mut self, cx: &mut Context<Self>) {
        self.key_filter
            .update(cx, |filter, cx| filter.set_text("", cx));
    }

    /// Opens the first key the filter lets through, as Enter in the filter does.
    fn open_first_shown(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(index) = self.entries.iter().position(|entry| self.shown(entry)) {
            self.select(index, window, cx);
        }
    }

    #[cfg(test)]
    pub fn shown_keys(&self) -> Vec<String> {
        let shown = self.entries.iter().filter(|entry| self.shown(entry));
        shown.map(|entry| entry.key.clone()).collect()
    }

    fn add_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.clear_filter(cx);
        let entry = self.entry(
            DataEntry {
                key: String::new(),
                value: DataValue::Text(String::new()),
            },
            None,
        );
        self.entries.push(entry);
        let index = self.entries.len() - 1;
        self.select(index, window, cx);
        // Naming it comes first.
        window.focus(&self.name_field.focus_handle(cx), cx);
    }

    /// Asks before taking a key out. Nothing reaches the cluster until the change is reviewed
    /// and applied, but a value typed in a new key would be lost for good.
    fn ask_to_remove(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(entry) = self.entries.iter().find(|entry| entry.id == id) else {
            return;
        };
        let text = entry.text(cx);
        // A key only just added, with neither a name nor a value, has nothing to lose.
        if entry.key.is_empty() && text.as_deref().is_some_and(str::is_empty) {
            return self.remove(id, window, cx);
        }
        let stored = self.base.iter().any(|base| base.key == entry.key);
        let (title, body) = match entry.key.as_str() {
            "" => (
                "Remove this key?".to_string(),
                "The key you added and its value go. This can't be undone.".to_string(),
            ),
            key if stored => (
                format!("Remove {key}?"),
                format!(
                    "{key} leaves the {}. Nothing changes in the cluster until you review and \
                     apply, and Discard changes brings it back.",
                    self.kind_name
                ),
            ),
            key => (
                format!("Remove {key}?"),
                format!("{key} isn't in the cluster yet, so its value goes for good."),
            ),
        };
        let view = cx.entity().downgrade();
        overlays::confirm(title, body, "Remove", window, cx, move |window, cx| {
            view.update(cx, |view, cx| view.remove(id, window, cx)).ok();
        });
    }

    fn remove(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.entries.iter().position(|entry| entry.id == id) else {
            return;
        };
        self.entries.remove(index);
        match self.selected {
            Some(selected) if selected == index => {
                self.selected = None;
                if self.entries.is_empty() {
                    self.show_selected_name(cx);
                } else {
                    self.select(index.min(self.entries.len() - 1), window, cx);
                }
            }
            // The selected key moved up a place.
            Some(selected) if selected > index => self.selected = Some(selected - 1),
            _ => {}
        }
        cx.notify();
    }

    /// What stops the keys from being saved, with the key it concerns.
    pub fn key_problems(&self) -> Vec<(usize, &'static str)> {
        self.entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                let duplicate = self.entries[..index]
                    .iter()
                    .any(|other| other.key == entry.key);
                let problem = key_problem(&entry.key)
                    .or(duplicate.then_some("Another key has the same name"));
                problem.map(|problem| (index, problem))
            })
            .collect()
    }

    /// Mistakes in the selected value, for languages where they are cheap to find.
    fn check_soon(&mut self, cx: &mut Context<Self>) {
        self.check = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(200))
                .await;
            this.update(cx, |this, cx| {
                let Some(entry) = this.selected.and_then(|index| this.entries.get(index)) else {
                    return;
                };
                if let EntryValue::Text {
                    editor: Some(editor),
                    ..
                } = &entry.value
                {
                    let problems = problems(entry.language, &editor.read(cx).text());
                    editor.update(cx, |editor, cx| editor.set_diagnostics(problems, cx));
                }
            })
            .ok();
        }));
    }

    pub fn current(&self, cx: &App) -> Vec<DataEntry> {
        self.entries.iter().map(|entry| entry.data(cx)).collect()
    }

    fn render_list(
        &self,
        can_edit: bool,
        widest: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let problems = self.key_problems();
        let base: BTreeMap<&str, &DataEntry> = self
            .base
            .iter()
            .map(|entry| (entry.key.as_str(), entry))
            .collect();
        let shown: Vec<_> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| self.shown(entry))
            .collect();
        let nothing_matches = shown.is_empty() && !self.entries.is_empty();
        let rows = shown.into_iter().map(|(index, entry)| {
            let on = self.selected == Some(index);
            let changed = self.show_changes
                && base
                    .get(entry.key.as_str())
                    .is_none_or(|before| **before != entry.data(cx));
            let wrong = problems.iter().any(|(problem, _)| *problem == index);
            let detail = match &entry.value {
                EntryValue::Binary { size, .. } => format!("Binary · {}", size_text(*size)),
                EntryValue::Text { .. } => entry.language.name().to_string(),
            };
            let name: SharedString = match entry.key.as_str() {
                "" => "Unnamed".into(),
                key => key.to_string().into(),
            };
            let id = entry.id;
            div()
                .id(("key", entry.id))
                .debug_selector(move || format!("key {}", entry.key))
                .group("key-row")
                .pl_3()
                .pr_2()
                .py_1p5()
                .flex()
                .items_center()
                .gap_2()
                .cursor_pointer()
                .when(on, |this| this.bg(theme::selected()))
                .when(!on, |this| this.hover(|this| this.bg(theme::hover())))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .truncate()
                                .font_family(theme::MONO)
                                .text_size(px(12.))
                                .text_color(if wrong {
                                    theme::error()
                                } else if entry.key.is_empty() {
                                    theme::faint()
                                } else {
                                    theme::text()
                                })
                                .child(name),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(theme::faint())
                                .child(detail),
                        ),
                )
                .when(changed, |this| {
                    this.child(div().size(px(6.)).rounded_full().bg(theme::accent()))
                })
                // Out of the way until the row is chosen or pointed at, but always holding its
                // place, so names don't shift under the pointer.
                .when(can_edit, |this| {
                    this.child(
                        div()
                            .flex_none()
                            .debug_selector(move || format!("remove key {}", entry.key))
                            .when(!on, |this| {
                                this.invisible()
                                    .group_hover("key-row", |this| this.visible())
                            })
                            .child(
                                IconButton::new(("remove-key", id), IconName::Trash, "Remove")
                                    .size(13.)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.ask_to_remove(id, window, cx)
                                    })),
                            ),
                    )
                })
                .on_click(cx.listener(move |this, _, window, cx| this.select(index, window, cx)))
        });
        div()
            .flex_none()
            .w(px(list_width(cx).clamp(NARROWEST_LIST, widest)))
            .h_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex_none()
                    .p_2()
                    .border_b_1()
                    .border_color(theme::border())
                    .debug_selector(|| "keys filter".into())
                    .on_action(cx.listener(|this, _: &editor::Newline, window, cx| {
                        this.open_first_shown(window, cx)
                    }))
                    .on_action(cx.listener(|this, _: &editor::Escape, _, cx| {
                        if this.needle.is_empty() {
                            cx.propagate();
                        } else {
                            this.clear_filter(cx);
                        }
                    }))
                    .child(
                        div()
                            .h(px(26.))
                            .px_2()
                            .flex()
                            .items_center()
                            .gap_2()
                            .rounded_md()
                            .border_1()
                            .border_color(theme::border())
                            .bg(theme::panel())
                            .text_size(px(12.))
                            .text_color(theme::text())
                            .child(Icon::new(IconName::Search).size(12.).color(theme::faint()))
                            .child(div().flex_1().min_w_0().child(self.key_filter.clone())),
                    ),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .id("keys")
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.list_scroll)
                            .py_1()
                            .children(rows)
                            .when(nothing_matches, |this| {
                                this.child(
                                    div()
                                        .px_3()
                                        .py_2()
                                        .text_size(px(12.))
                                        .text_color(theme::faint())
                                        .child("No keys match"),
                                )
                            }),
                    )
                    .child(scrollbar(
                        &self.list_scroll,
                        &self.list_bar,
                        gpui::Axis::Vertical,
                    )),
            )
            .when(can_edit, |this| {
                this.child(
                    div()
                        .flex_none()
                        .p_2()
                        .border_t_1()
                        .border_color(theme::border())
                        .child(
                            Button::new("add-key", "Add key")
                                .icon(IconName::Plus)
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.add_key(window, cx)),
                                ),
                        ),
                )
            })
    }

    fn render_value(&mut self, window: &mut Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        let Some(index) = self.selected.filter(|index| *index < self.entries.len()) else {
            let text = format!("This {} has no keys yet.", self.kind_name);
            return empty(text).into_any_element();
        };
        let editor = self.ensure_editor(index, window, cx);
        let problem = self
            .key_problems()
            .into_iter()
            .find(|(problem, _)| *problem == index)
            .map(|(_, problem)| problem);
        let entry = &self.entries[index];
        let id = entry.id;
        let language = entry.language;
        let binary = matches!(entry.value, EntryValue::Binary { .. });
        let view = cx.entity().downgrade();
        let header = div()
            .flex_none()
            .h(px(40.))
            .px_3()
            .flex()
            .items_center()
            .gap_2()
            .border_b_1()
            .border_color(theme::border())
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h(px(26.))
                    .px_2()
                    .flex()
                    .items_center()
                    .rounded_md()
                    .border_1()
                    .border_color(if problem.is_some() {
                        theme::error()
                    } else {
                        theme::border()
                    })
                    .bg(theme::panel())
                    .font_family(theme::MONO)
                    .text_size(px(12.))
                    .text_color(theme::text())
                    .child(div().flex_1().min_w_0().child(self.name_field.clone())),
            )
            .when(!binary, |this| {
                this.child(
                    div()
                        .id("language")
                        .flex_none()
                        .h(px(26.))
                        .px_2()
                        .flex()
                        .items_center()
                        .gap_1()
                        .rounded_md()
                        .text_size(px(12.))
                        .text_color(theme::muted())
                        .cursor_pointer()
                        .hover(|this| this.bg(theme::raised()).text_color(theme::text()))
                        .child(language.name())
                        .child(Icon::new(IconName::ChevronDown).size(12.))
                        .on_click(move |event, window, cx| {
                            let pick = |language: Option<Language>| {
                                let view = view.clone();
                                move |_: &mut Window, cx: &mut App| {
                                    view.update(cx, |view, cx| {
                                        view.choose_language(id, language, cx)
                                    })
                                    .ok();
                                }
                            };
                            let mut items =
                                vec![MenuItem::plain("Detect automatically", pick(None))];
                            items.push(MenuItem::Separator);
                            items.extend(Language::ALL.iter().map(|option| {
                                MenuItem::plain(option.name(), pick(Some(*option)))
                                    .checked(*option == language)
                            }));
                            let position = event.position() + point(px(0.), px(12.));
                            overlays::show_menu(items, position, window, cx);
                        }),
                )
            });
        let entry = &self.entries[index];
        let body = match (&entry.value, editor) {
            (EntryValue::Binary { size, .. }, _) => empty(format!(
                "This value is {} of binary data, which can't be edited as text.",
                size_text(*size)
            ))
            .into_any_element(),
            (_, Some(editor)) => div()
                .flex_1()
                .min_h_0()
                .child(editor.cached(crate::components::kept()))
                .into_any_element(),
            (_, None) => empty("").into_any_element(),
        };
        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .child(header)
            .children(problem.map(|problem| banner(Tone::Error, problem)))
            .child(body)
            .into_any_element()
    }
}

fn set_language(entry: &mut Entry, language: Language, chosen: bool, cx: &mut App) {
    entry.language = language;
    entry.chosen = chosen;
    if let EntryValue::Text {
        editor: Some(editor),
        ..
    } = &entry.value
    {
        editor.update(cx, |editor, cx| {
            editor.set_language(language, cx);
            // The old language's mistakes no longer apply.
            editor.set_diagnostics(Vec::new(), cx);
        });
    }
}

/// Mistakes that can be found without knowing what the file is for.
fn problems(language: Language, text: &str) -> Vec<Diagnostic> {
    match language {
        Language::Json if !text.trim().is_empty() => {
            let Err(error) = serde_json::from_str::<serde_json::Value>(text) else {
                return Vec::new();
            };
            let start = text
                .split_inclusive('\n')
                .take(error.line().saturating_sub(1))
                .map(str::len)
                .sum::<usize>();
            let line_end = text[start..]
                .find('\n')
                .map_or(text.len(), |end| start + end);
            let at = (start + error.column().saturating_sub(1)).min(line_end);
            // Point at the character, or the one before at the end of a line.
            let floor = |offset: usize| (0..=offset).rev().find(|o| text.is_char_boundary(*o));
            let begin = floor(at.min(line_end.saturating_sub(1)).max(start)).unwrap_or(start);
            let end = text[begin..]
                .chars()
                .next()
                .map_or(begin, |c| begin + c.len_utf8())
                .max(begin + 1)
                .min(text.len());
            vec![Diagnostic {
                range: begin..end,
                severity: Severity::Error,
                message: error.to_string().into(),
            }]
        }
        Language::Yaml => structural_problems(text),
        _ => Vec::new(),
    }
}

impl Focusable for KeysEditor {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        let editor = self
            .selected
            .and_then(|index| self.entries.get(index))
            .and_then(|entry| match &entry.value {
                EntryValue::Text {
                    editor: Some(editor),
                    ..
                } => Some(editor.focus_handle(cx)),
                _ => None,
            });
        editor.unwrap_or_else(|| self.focus_handle.clone())
    }
}

impl Render for KeysEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let can_edit = self.can_edit;
        // A width left in a wider window mustn't crowd out the value in this one.
        let widest = (window.viewport_size().width.as_f32() * 0.5).max(NARROWEST_LIST);
        let list = self.render_list(can_edit, widest, cx).into_any_element();
        let value = self.render_value(window, cx);
        // Wide enough to grab, though only the line between the two shows.
        let handle = div()
            .id("keys-divider")
            .debug_selector(|| "keys divider".into())
            .absolute()
            .top_0()
            .bottom_0()
            .left(px(-4.))
            .w(px(9.))
            .cursor_col_resize()
            .occlude()
            .on_drag(ListDrag, |_, _, _, cx| cx.new(|_| NoPreview))
            .on_click(|event, _, cx| {
                if event.click_count() == 2 {
                    set_list_width(None, cx);
                }
            });
        let divider = div()
            .relative()
            .flex_none()
            .w(px(1.))
            .h_full()
            .bg(theme::border())
            .child(gpui::deferred(handle));
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .on_drag_move(|event: &DragMoveEvent<ListDrag>, _, cx| {
                let width = event.event.position.x - event.bounds.left();
                // The value keeps at least as much room as the list.
                let most = (event.bounds.size.width * 0.5).max(px(NARROWEST_LIST));
                let width = width.clamp(px(NARROWEST_LIST), most);
                set_list_width(Some(width.as_f32()), cx);
            })
            .child(list)
            .child(divider)
            .child(value)
            .track_focus(&self.focus_handle)
            .size_full()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_mistakes_in_json_and_yaml() {
        let json = problems(Language::Json, "{\n  \"a\": 1,\n}\n");
        assert_eq!(json.len(), 1);
        assert_eq!(
            json[0].range,
            12..13,
            "the closing brace after a trailing comma"
        );
        assert!(problems(Language::Json, "{\"a\": 1}").is_empty());
        assert!(problems(Language::Json, "").is_empty());
        assert!(problems(Language::Json, "{\"a\": ").len() == 1);
        assert_eq!(problems(Language::Yaml, "a: 1\n  oops\n").len(), 0);
        assert_eq!(problems(Language::Yaml, "a: 1\noops\n").len(), 1);
        assert!(problems(Language::Shell, "((( ").is_empty());
    }
}
