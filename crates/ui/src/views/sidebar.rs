use std::{ops::Range, path::PathBuf, sync::Arc};

use editor::{Editor, EditorEvent};
use gpui::{
    AnyElement, App, Axis, Context, Div, DragMoveEvent, Entity, Focusable as _, IntoElement,
    MouseButton, ParentElement, PathPromptOptions, Pixels, Point, Render, ScrollHandle,
    SharedString, Stateful, Styled, UniformListScrollHandle, Window, div, point, prelude::*, px,
    uniform_list,
};
use services_api::{Connection, ContextId, Kind, Tone};

use crate::{
    assets::IconName,
    components::{
        DragPreview, Icon, IconButton, MenuItem, NoPreview, OneWayScroll as _, ScrollbarState,
        checkbox, connection_dot, scrollbar, tooltip,
    },
    nav::{self, Destination, Folder},
    overlays, shell,
    stores::{
        AppState,
        contexts::{ContextStore, Selected},
        settings::ContextSettings,
    },
    theme,
};

const ROW_HEIGHT: f32 = 25.;
const INDENT: f32 = 18.;
const MIN_NAV_HEIGHT: Pixels = px(120.);
const CONTEXTS_FOLDER: &str = "contexts";

pub struct Sidebar {
    nav: Vec<NavRow>,
    kinds: Vec<Kind>,
    current: Option<Destination>,
    renaming: Option<(Target, Entity<Editor>)>,
    contexts_scroll: ScrollHandle,
    contexts_bar: ScrollbarState,
    nav_scroll: UniformListScrollHandle,
    nav_bar: ScrollbarState,
    height: Pixels,
}

#[derive(Clone, Debug, PartialEq)]
enum Target {
    Context(ContextId),
    Group(String),
}

enum NavRow {
    Folder {
        id: String,
        label: Arc<str>,
        icon: IconName,
        open: bool,
        depth: usize,
    },
    Entry {
        label: Arc<str>,
        destination: Destination,
        depth: usize,
    },
}

#[derive(Clone)]
struct ContextDrag(ContextId);

#[derive(Clone)]
struct GroupDrag(String);

#[derive(Clone)]
struct DividerDrag;

impl Sidebar {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let state = AppState::get(cx).clone();
        cx.observe(&state.contexts, |this, _, cx| this.rebuild(cx))
            .detach();
        // Helm's folder comes and goes with its extension.
        cx.observe(&state.extensions, |this, _, cx| this.rebuild(cx))
            .detach();
        // For the counts next to the lists that are open.
        cx.observe(&state.resources, |_, _, cx| cx.notify())
            .detach();
        // The divider above the contexts can be reset by a double click.
        let mut height = state.settings.read(cx).get().contexts_height;
        cx.observe(&state.settings, move |_, settings, cx| {
            let now = settings.read(cx).get().contexts_height;
            if now != height {
                height = now;
                cx.notify();
            }
        })
        .detach();
        let mut sidebar = Self {
            nav: Vec::new(),
            kinds: Vec::new(),
            current: None,
            renaming: None,
            contexts_scroll: ScrollHandle::new(),
            contexts_bar: ScrollbarState::default(),
            nav_scroll: UniformListScrollHandle::new(),
            nav_bar: ScrollbarState::default(),
            height: px(0.),
        };
        sidebar.rebuild(cx);
        sidebar
    }

    pub fn set_current(&mut self, current: Option<Destination>, cx: &mut Context<Self>) {
        if self.current != current {
            self.current = current;
            cx.notify();
        }
    }

    fn rebuild(&mut self, cx: &mut Context<Self>) {
        self.kinds = shell::kinds(cx);
        let toggled = &AppState::get(cx).settings.read(cx).get().toggled_folders;
        let mut rows = Vec::new();
        for folder in nav::folders(&self.kinds) {
            add_rows(&folder, "", 0, &|id| toggled.contains(id), &mut rows);
        }
        self.nav = rows;
        cx.notify();
    }

    fn toggle_folder(&mut self, id: &str, cx: &mut Context<Self>) {
        AppState::get(cx)
            .settings
            .clone()
            .update(cx, |settings, cx| {
                settings.update(cx, |settings| {
                    if !settings.toggled_folders.remove(id) {
                        settings.toggled_folders.insert(id.to_string());
                    }
                })
            });
        self.rebuild(cx);
    }

    fn is_open(&self, id: &str, cx: &App) -> bool {
        !AppState::get(cx)
            .settings
            .read(cx)
            .get()
            .toggled_folders
            .contains(id)
    }

    fn rename(&mut self, target: Target, window: &mut Window, cx: &mut Context<Self>) {
        let contexts = AppState::get(cx).contexts.read(cx);
        let name = match &target {
            Target::Context(id) => contexts.label(id, cx),
            Target::Group(id) => contexts
                .groups(cx)
                .iter()
                .find(|group| group.id == *id)
                .map(|group| group.name.clone())
                .unwrap_or_default(),
        };
        let input = editor::text_field("", window, cx);
        input.update(cx, |input, cx| {
            input.set_text(&name, cx);
            input.go_to(0..name.len(), cx);
        });
        window.focus(&input.focus_handle(cx), cx);
        cx.subscribe(&input, |this, _, event, cx| {
            if *event == EditorEvent::Blurred {
                this.finish_rename(true, cx);
            }
        })
        .detach();
        self.renaming = Some((target, input));
        cx.notify();
    }

    fn finish_rename(&mut self, keep: bool, cx: &mut Context<Self>) {
        let Some((target, input)) = self.renaming.take() else {
            return;
        };
        cx.notify();
        if !keep {
            return;
        }
        let name = input.read(cx).text();
        AppState::get(cx)
            .contexts
            .clone()
            .update(cx, |contexts, cx| match target {
                Target::Context(id) => contexts.rename(&id, &name, cx),
                Target::Group(id) => {
                    if !name.trim().is_empty() {
                        contexts.edit_group(&id, cx, |group| group.name = name.trim().to_string());
                    }
                }
            });
    }

    fn new_group(
        &mut self,
        context: Option<ContextId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let contexts = AppState::get(cx).contexts.clone();
        let group = contexts.update(cx, |contexts, cx| {
            let group = contexts.add_group("New group", cx);
            if let Some(context) = context {
                contexts.move_context(&context, Some(group.clone()), None, cx);
            }
            group
        });
        if !self.is_open(CONTEXTS_FOLDER, cx) {
            self.toggle_folder(CONTEXTS_FOLDER, cx);
        }
        self.rename(Target::Group(group), window, cx);
    }

    fn add_kubeconfig(&mut self, cx: &mut Context<Self>) {
        let state = AppState::get(cx).clone();
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Add".into()),
        });
        cx.spawn(async move |_, cx| {
            let paths: Vec<PathBuf> = match paths.await {
                Ok(Ok(Some(paths))) => paths,
                Ok(Ok(None)) | Err(_) => return,
                Ok(Err(error)) => return log::error!("could not ask for a file: {error:#}"),
            };
            let Some(added) = cx.update(|cx| state.host.add_kubeconfigs(paths.clone(), cx)) else {
                return;
            };
            match added.await {
                Ok(()) => {
                    state.settings.update(cx, |settings, cx| {
                        settings.update(cx, |settings| {
                            for path in paths {
                                if !settings.kubeconfigs.contains(&path) {
                                    settings.kubeconfigs.push(path);
                                }
                            }
                        })
                    });
                    state
                        .contexts
                        .update(cx, |contexts, cx| contexts.reload(cx));
                }
                Err(error) => state.notifications.update(cx, |notifications, cx| {
                    let title = "Could not read that kubeconfig";
                    notifications.push(Tone::Error, title, error.message, cx)
                }),
            }
        })
        .detach();
    }

    fn add_menu(&mut self, event: &gpui::ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.entity();
        let contexts = AppState::get(cx).contexts.clone();
        let mut items = vec![MenuItem::new("New group", IconName::Folder, {
            let this = this.clone();
            move |window, cx| this.update(cx, |this, cx| this.new_group(None, window, cx))
        })];
        if AppState::get(cx).host.has_files() {
            items.push(MenuItem::new("Add kubeconfig…", IconName::File, {
                let this = this.clone();
                move |_, cx| this.update(cx, |this, cx| this.add_kubeconfig(cx))
            }));
        }
        items.push(MenuItem::new("Reload contexts", IconName::Restart, {
            let contexts = contexts.clone();
            move |_, cx| contexts.update(cx, |contexts, cx| contexts.reload(cx))
        }));
        let store = contexts.read(cx);
        let hidden: Vec<_> = store
            .list(cx)
            .filter(|context| context.hidden)
            .map(|context| (context.id.clone(), store.label(&context.id, cx)))
            .collect();
        if !hidden.is_empty() {
            items.push(MenuItem::Header("Hidden contexts".into()));
            for (id, label) in hidden {
                let contexts = contexts.clone();
                items.push(MenuItem::new(
                    format!("Show {label}"),
                    IconName::Eye,
                    move |_, cx| {
                        contexts.update(cx, |contexts, cx| contexts.set_hidden(&id, false, cx))
                    },
                ));
            }
        }
        overlays::show_menu(items, event.position() + point(px(0.), px(12.)), window, cx);
    }

    fn context_menu(
        &mut self,
        context: &ContextSettings,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let this = cx.entity();
        let store = AppState::get(cx).contexts.clone();
        let id = context.id.clone();
        let update = |change: fn(&mut ContextStore, &ContextId, &mut Context<ContextStore>)| {
            let (store, id) = (store.clone(), id.clone());
            move |_: &mut Window, cx: &mut App| store.update(cx, |store, cx| change(store, &id, cx))
        };
        let mut items = vec![MenuItem::new("Rename", IconName::Edit, {
            let (this, id) = (this.clone(), id.clone());
            move |window, cx| {
                this.update(cx, |this, cx| {
                    this.rename(Target::Context(id.clone()), window, cx)
                })
            }
        })];
        if context.name.is_some() {
            let reset = update(|store, id, cx| store.rename(id, "", cx));
            items.push(MenuItem::new("Use original name", IconName::Undo, reset));
        }
        let startup = if context.connect_at_startup {
            update(|store, id, cx| store.set_connect_at_startup(id, false, cx))
        } else {
            update(|store, id, cx| store.set_connect_at_startup(id, true, cx))
        };
        items.push(
            MenuItem::new("Connect at startup", IconName::Power, startup)
                .checked(context.connect_at_startup),
        );
        let source = store
            .read(cx)
            .info(&id)
            .map(|info| PathBuf::from(&info.source));
        if let Some(source) =
            source.filter(|path| AppState::get(cx).host.has_files() && path.is_absolute())
        {
            items.push(MenuItem::new(
                "Open kubeconfig",
                IconName::File,
                move |_, cx| cx.open_with_system(&source),
            ));
        }
        let hide = update(|store, id, cx| store.set_hidden(id, true, cx));
        items.push(MenuItem::new("Hide", IconName::EyeOff, hide));

        items.push(MenuItem::Header("Move to group".into()));
        let current = store.read(cx).group_of(context, cx);
        let ungroup = update(|store, id, cx| store.move_context(id, None, None, cx));
        items.push(
            MenuItem::new("No group", IconName::Contexts, ungroup)
                .checked(current.is_none())
                .disabled(current.is_none()),
        );
        for group in store.read(cx).groups(cx) {
            let (store, id, target) = (store.clone(), id.clone(), group.id.clone());
            let here = current.as_ref() == Some(&group.id);
            let icon = nav::context_group_icon(group.shown_icon());
            let item = MenuItem::new(group.name.clone(), icon, move |_, cx| {
                store.update(cx, |store, cx| {
                    store.move_context(&id, Some(target.clone()), None, cx)
                })
            });
            items.push(item.checked(here).disabled(here));
        }
        items.push(MenuItem::new(
            "New group",
            IconName::Plus,
            move |window, cx| {
                this.update(cx, |this, cx| this.new_group(Some(id.clone()), window, cx))
            },
        ));
        overlays::show_menu(items, position, window, cx);
    }

    fn group_menu(
        &mut self,
        id: &str,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let store = AppState::get(cx).contexts.clone();
        let Some(group) = store
            .read(cx)
            .groups(cx)
            .iter()
            .find(|group| group.id == id)
            .cloned()
        else {
            return;
        };
        let this = cx.entity();
        let shown = group.shown_icon();
        let selected = nav::GROUP_ICONS
            .iter()
            .position(|(icon, ..)| *icon == shown);
        let target = Target::Group(group.id.clone());
        let items = vec![
            MenuItem::new("Rename", IconName::Edit, move |window, cx| {
                this.update(cx, |this, cx| this.rename(target.clone(), window, cx))
            }),
            MenuItem::Header("Icon".into()),
            MenuItem::Icons {
                icons: nav::GROUP_ICONS
                    .iter()
                    .map(|(_, label, icon)| ((*label).into(), *icon))
                    .collect(),
                selected: selected.unwrap_or_default(),
                handler: {
                    let (store, id) = (store.clone(), group.id.clone());
                    std::rc::Rc::new(move |index, _, cx| {
                        let icon = nav::GROUP_ICONS.get(index).map(|(icon, ..)| *icon);
                        store.update(cx, |store, cx| {
                            store.edit_group(&id, cx, |group| group.icon = icon)
                        })
                    })
                },
            },
            MenuItem::new("Delete group", IconName::Trash, move |_, cx| {
                store.update(cx, |store, cx| store.delete_group(&group.id, cx))
            })
            .danger(),
        ];
        overlays::show_menu(items, position, window, cx);
    }

    fn rename_input(&self, target: &Target, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (renaming, input) = self.renaming.as_ref()?;
        (renaming == target).then(|| {
            div()
                .flex_1()
                .min_w_0()
                .px_1()
                .rounded_sm()
                .border_1()
                .border_color(theme::accent())
                .bg(theme::background())
                .on_action(
                    cx.listener(|this, _: &editor::Newline, _, cx| this.finish_rename(true, cx)),
                )
                .on_action(
                    cx.listener(|this, _: &editor::Escape, _, cx| this.finish_rename(false, cx)),
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(input.clone())
                .into_any_element()
        })
    }

    fn render_context(
        &self,
        context: &ContextSettings,
        group: Option<&String>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let store = AppState::get(cx).contexts.clone();
        let contexts = store.read(cx);
        let id = context.id.clone();
        let label: SharedString = contexts.label(&id, cx).into();
        let selected = contexts.is_selected(&id);
        let connection = contexts.connection(&id);
        let (note, description) = match &connection {
            Connection::Disconnected => (String::new(), "Not connected".to_string()),
            Connection::Connecting => ("connecting".into(), "Connecting…".into()),
            Connection::Connected {
                version,
                latency_ms,
            } => (format!("{latency_ms}ms"), format!("Connected, {version}")),
            Connection::Error(message) => ("unreachable".into(), message.clone()),
        };
        let mut help = format!("{id}\n{description}");
        if context.connect_at_startup {
            help += "\nConnects at startup";
        }
        help += "\nClick the name to work in only this context";
        let failed = matches!(connection, Connection::Error(_));

        let rename = self.rename_input(&Target::Context(id.clone()), cx);
        let editing = rename.is_some();
        let name = rename.unwrap_or_else(|| {
            let (store, id) = (store.clone(), id.clone());
            div()
                .id("name")
                .flex_1()
                .min_w_0()
                .truncate()
                .child(label.clone())
                .on_click(move |_, _, cx| store.update(cx, |store, cx| store.solo(&id, cx)))
                .into_any_element()
        });
        let toggle = {
            let (store, id) = (store.clone(), id.clone());
            move |_: &gpui::ClickEvent, _: &mut Window, cx: &mut App| {
                store.update(cx, |store, cx| store.set_selected(&id, !selected, cx));
                cx.stop_propagation();
            }
        };
        let state = if selected {
            Selected::All
        } else {
            Selected::None
        };
        let (menu_context, button_context) = (context.clone(), context.clone());
        let drop = {
            let (store, id, group) = (store.clone(), id.clone(), group.cloned());
            move |drag: &ContextDrag, _: &mut Window, cx: &mut App| {
                store.update(cx, |store, cx| {
                    store.move_context(&drag.0, group.clone(), Some(&id), cx)
                })
            }
        };
        row(SharedString::from(format!("context:{id}")), 1)
            .group("row")
            .gap_2()
            .text_color(if selected {
                theme::text()
            } else {
                theme::muted()
            })
            .child(checkbox("select", state).on_click(toggle))
            .child(connection_dot(&connection))
            .child(name)
            .when(!editing, |this| {
                this.child(
                    div()
                        .relative()
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_end()
                        .min_w(px(18.))
                        .child(
                            div()
                                .font_family(theme::MONO)
                                .text_size(px(11.))
                                .text_color(if failed {
                                    theme::error()
                                } else {
                                    theme::faint()
                                })
                                .group_hover("row", |this| this.invisible())
                                .child(note),
                        )
                        .child(
                            div()
                                .absolute()
                                .right_0()
                                .invisible()
                                .group_hover("row", |this| this.visible())
                                .child(
                                    IconButton::new("more", IconName::More, "Context options")
                                        .size(12.)
                                        .on_click(cx.listener(
                                            move |this, event: &gpui::ClickEvent, window, cx| {
                                                this.context_menu(
                                                    &button_context,
                                                    event.position(),
                                                    window,
                                                    cx,
                                                )
                                            },
                                        )),
                                ),
                        ),
                )
                .tooltip(tooltip(help))
                .on_drag(ContextDrag(id), move |_, _, _, cx| {
                    cx.new(|_| DragPreview(label.clone()))
                })
            })
            .drag_over::<ContextDrag>(|this, _, _, _| this.border_color(theme::accent()))
            .on_drop(drop)
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                    this.context_menu(&menu_context, event.position, window, cx)
                }),
            )
            .into_any_element()
    }

    fn render_contexts(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let store = AppState::get(cx).contexts.clone();
        let contexts = store.read(cx);
        let visible: Vec<_> = contexts
            .list(cx)
            .filter(|context| !context.hidden)
            .cloned()
            .collect();
        let selected = visible
            .iter()
            .filter(|context| contexts.is_selected(&context.id))
            .count();
        let open = self.is_open(CONTEXTS_FOLDER, cx);
        let all = selected == visible.len() && selected > 0;

        let header = row("contexts", 0)
            .gap_1p5()
            .child(
                Icon::new(IconName::Chevron)
                    .size(10.)
                    .color(theme::faint())
                    .open(open),
            )
            .child(Icon::new(IconName::Contexts).color(theme::folder()))
            .child(div().flex_1().child("Contexts"))
            .child(count(format!("{selected}/{}", visible.len())))
            .child({
                let store = store.clone();
                div()
                    .id("all")
                    .text_size(px(12.))
                    .text_color(theme::accent())
                    .hover(|this| this.underline())
                    .child(if all { "None" } else { "All" })
                    .tooltip(tooltip(if all {
                        "Disconnect from every context"
                    } else {
                        "Connect to every context"
                    }))
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        store.update(cx, |store, cx| store.select_all(!all, cx))
                    })
            })
            .child(
                IconButton::new("add", IconName::Plus, "Add a group or kubeconfig")
                    .size(12.)
                    .on_click(cx.listener(Self::add_menu)),
            )
            .on_click(cx.listener(|this, _, _, cx| this.toggle_folder(CONTEXTS_FOLDER, cx)))
            .drag_over::<ContextDrag>(|this, _, _, _| this.bg(theme::accent().opacity(0.15)))
            .on_drop({
                let store = store.clone();
                move |drag: &ContextDrag, _, cx| {
                    store.update(cx, |store, cx| store.move_context(&drag.0, None, None, cx))
                }
            });
        let mut rows = vec![header.into_any_element()];

        if let Some(error) = &contexts.error {
            rows.push(
                div()
                    .px_3()
                    .py_1()
                    .text_size(px(12.))
                    .text_color(theme::error())
                    .child(error.message.clone())
                    .into_any_element(),
            );
        } else if contexts.is_loaded() && visible.is_empty() {
            rows.push(
                div()
                    .px_3()
                    .py_1()
                    .text_size(px(12.))
                    .text_color(theme::muted())
                    .child("No contexts found. Add a kubeconfig to get started.")
                    .into_any_element(),
            );
        }
        if !open {
            let summary = visible
                .iter()
                .filter(|context| contexts.is_selected(&context.id))
                .map(|context| {
                    div()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .child(connection_dot(&contexts.connection(&context.id)))
                        .child(
                            div()
                                .max_w(px(180.))
                                .truncate()
                                .child(contexts.label(&context.id, cx)),
                        )
                });
            rows.push(
                div()
                    .id("summary")
                    .flex()
                    .flex_wrap()
                    .gap_x_3()
                    .pl(px(30.))
                    .pr_3()
                    .pb_1()
                    .text_size(px(12.))
                    .text_color(theme::muted())
                    .cursor_pointer()
                    .when(selected == 0, |this| this.child("None selected"))
                    .children(summary)
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_folder(CONTEXTS_FOLDER, cx)))
                    .into_any_element(),
            );
            return rows;
        }

        let groups = contexts.groups(cx).to_vec();
        let (loose, grouped): (Vec<_>, Vec<_>) = visible
            .into_iter()
            .partition(|context| contexts.group_of(context, cx).is_none());
        rows.extend(
            loose
                .iter()
                .map(|context| self.render_context(context, None, cx)),
        );
        for group in groups {
            let members: Vec<_> = grouped
                .iter()
                .filter(|context| context.group.as_ref() == Some(&group.id))
                .collect();
            let folder = format!("group:{}", group.id);
            let open = self.is_open(&folder, cx);
            let state = store.read(cx).group_selection(&group.id, cx);
            // A closed group mustn't hide that something in it is wrong.
            let trouble = members
                .iter()
                .map(|context| store.read(cx).connection(&context.id))
                .filter(|connection| {
                    matches!(connection, Connection::Error(_) | Connection::Connecting)
                })
                .max_by_key(|connection| matches!(connection, Connection::Error(_)))
                .filter(|_| !open);
            let on = members
                .iter()
                .filter(|context| store.read(cx).is_selected(&context.id))
                .count();
            let rename = self.rename_input(&Target::Group(group.id.clone()), cx);
            let editing = rename.is_some();
            let (toggle, into, before) = (store.clone(), store.clone(), store.clone());
            let (toggle_id, into_id, before_id) =
                (group.id.clone(), group.id.clone(), group.id.clone());
            let (menu_id, button_id) = (group.id.clone(), group.id.clone());
            let name: SharedString = group.name.clone().into();
            let header = row(SharedString::from(folder.clone()), 0)
                .group("row")
                .pl(px(22.))
                .gap_1p5()
                .child(Icon::new(IconName::Chevron).size(10.).color(theme::faint()).open(open))
                .child(checkbox("group", state).on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    toggle.update(cx, |store, cx| store.toggle_group(&toggle_id, cx))
                }))
                .child(
                    Icon::new(nav::context_group_icon(group.shown_icon())).color(theme::folder()),
                )
                .child(rename.unwrap_or_else(|| {
                    div().flex_1().min_w_0().truncate().child(name.clone()).into_any_element()
                }))
                .when(!editing, |this| {
                    this.children(trouble.map(|connection| connection_dot(&connection)))
                        .child(
                            div()
                                .relative()
                                .flex_none()
                                .min_w(px(18.))
                                .flex()
                                .justify_end()
                                .child(
                                    count(format!("{on}/{}", members.len()))
                                        .group_hover("row", |this| this.invisible()),
                                )
                                .child(
                                    div()
                                        .absolute()
                                        .right_0()
                                        .invisible()
                                        .group_hover("row", |this| this.visible())
                                        .child(
                                            IconButton::new("more", IconName::More, "Group options")
                                                .size(12.)
                                                .on_click(cx.listener(
                                                    move |this, event: &gpui::ClickEvent, window, cx| {
                                                        this.group_menu(&button_id, event.position(), window, cx)
                                                    },
                                                )),
                                        ),
                                ),
                        )
                        .on_drag(GroupDrag(group.id.clone()), move |_, _, _, cx| {
                            cx.new(|_| DragPreview(name.clone()))
                        })
                        .on_click(cx.listener(move |this, _, _, cx| this.toggle_folder(&folder, cx)))
                })
                .drag_over::<ContextDrag>(|this, _, _, _| this.bg(theme::accent().opacity(0.15)))
                .on_drop(move |drag: &ContextDrag, _, cx| {
                    into.update(cx, |store, cx| {
                        store.move_context(&drag.0, Some(into_id.clone()), None, cx)
                    })
                })
                .drag_over::<GroupDrag>(|this, _, _, _| this.border_color(theme::accent()))
                .on_drop(move |drag: &GroupDrag, _, cx| {
                    before.update(cx, |store, cx| store.move_group(&drag.0, &before_id, cx))
                })
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                        this.group_menu(&menu_id, event.position, window, cx)
                    }),
                );
            rows.push(header.into_any_element());
            if !open {
                continue;
            }
            if members.is_empty() {
                rows.push(
                    div()
                        .pl(px(40.))
                        .text_size(px(12.))
                        .text_color(theme::faint())
                        .child("Drag contexts here")
                        .into_any_element(),
                );
            }
            for context in members {
                rows.push(self.render_context(context, Some(&group.id), cx));
            }
        }
        rows
    }

    fn render_nav(
        &mut self,
        range: Range<usize>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let resources = AppState::get(cx).resources.read(cx);
        range
            .filter_map(|index| {
                let element = match self.nav.get(index)? {
                    NavRow::Folder {
                        id,
                        label,
                        icon,
                        open,
                        depth,
                    } => {
                        let id = id.clone();
                        row(index, *depth)
                            .gap_1p5()
                            .child(
                                Icon::new(IconName::Chevron)
                                    .size(10.)
                                    .color(theme::faint())
                                    .open(*open),
                            )
                            .child(Icon::new(*icon).color(theme::folder()))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .child(SharedString::from(label.clone())),
                            )
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.toggle_folder(&id, cx)),
                            )
                    }
                    NavRow::Entry {
                        label,
                        destination,
                        depth,
                    } => {
                        let on = self.current.as_ref() == Some(destination);
                        let total = match destination {
                            Destination::List(key) => {
                                resources.open_list(key).map(|list| list.read(cx).len())
                            }
                            Destination::Clusters | Destination::Extensions => None,
                        };
                        let (clicked, aux) = (destination.clone(), destination.clone());
                        row(index, *depth)
                            .pl(px(INDENT * *depth as f32 + 24.))
                            .text_color(if on {
                                theme::on_selected()
                            } else {
                                theme::muted()
                            })
                            .when(on, |this| this.bg(theme::selected()))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .child(SharedString::from(label.clone())),
                            )
                            .children(total.map(|total| count(total.to_string())))
                            .on_click(move |event, window, cx| {
                                let new_tab = event.modifiers().secondary(cx);
                                shell::navigate(clicked.clone(), new_tab, window, cx)
                            })
                            .on_aux_click(move |event, window, cx| {
                                if event.is_middle_click() {
                                    shell::navigate(aux.clone(), true, window, cx)
                                }
                            })
                    }
                };
                Some(element.into_any_element())
            })
            .collect()
    }

    fn resize(&mut self, event: &DragMoveEvent<DividerDrag>, cx: &mut Context<Self>) {
        let height = event.event.position.y - event.bounds.top();
        let height = height.clamp(
            px(60.),
            (event.bounds.size.height - MIN_NAV_HEIGHT).max(px(60.)),
        );
        AppState::get(cx)
            .settings
            .clone()
            .update(cx, |settings, cx| {
                settings.update(cx, |settings| {
                    settings.contexts_height = Some(height.as_f32())
                })
            });
    }
}

fn add_rows(
    folder: &Folder,
    parent: &str,
    depth: usize,
    toggled: &impl Fn(&str) -> bool,
    rows: &mut Vec<NavRow>,
) {
    let id = format!("{parent}/{}", folder.label);
    let open = folder.open_by_default != toggled(&id);
    rows.push(NavRow::Folder {
        id: id.clone(),
        label: folder.label.clone(),
        icon: folder.icon,
        open,
        depth,
    });
    if !open {
        return;
    }
    for child in &folder.folders {
        add_rows(child, &id, depth + 1, toggled, rows);
    }
    rows.extend(folder.entries.iter().map(|entry| NavRow::Entry {
        label: entry.label.clone(),
        destination: entry.destination.clone(),
        depth: depth + 1,
    }));
}

/// One line of the sidebar, with a guide line for each folder it is inside of.
fn row(id: impl Into<gpui::ElementId>, depth: usize) -> Stateful<Div> {
    div()
        .id(id)
        .relative()
        .w_full()
        .h(px(ROW_HEIGHT))
        .flex_none()
        .flex()
        .items_center()
        .pl(px(8.
            + INDENT * depth as f32
            + if depth > 0 { 14. } else { 0. }))
        .pr_3()
        .border_t_1()
        .border_color(gpui::transparent_black())
        .cursor_pointer()
        .hover(|this| this.bg(theme::hover()))
        .children((0..depth).map(|level| {
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .left(px(12.5 + INDENT * level as f32))
                .w(px(1.))
                .bg(theme::border())
        }))
}

fn count(text: String) -> Div {
    div()
        .flex_none()
        .font_family(theme::MONO)
        .text_size(px(11.))
        .text_color(theme::faint())
        .child(text)
}

impl Render for Sidebar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let contexts = self.render_contexts(cx);
        let saved = AppState::get(cx).settings.read(cx).get().contexts_height;
        let open = self.is_open(CONTEXTS_FOLDER, cx);
        // Up to most of the window, but never so much that the objects below disappear.
        let most =
            (window.viewport_size().height * 0.8).min((self.height - MIN_NAV_HEIGHT).max(px(60.)));
        let this = cx.entity();
        let divider = div()
            .id("contexts-divider")
            .absolute()
            .left_0()
            .right_0()
            .top(px(-4.))
            .h(px(9.))
            .cursor_row_resize()
            .occlude()
            .on_drag(DividerDrag, |_, _, _, cx| cx.new(|_| NoPreview))
            .on_click(|event, _, cx| {
                if event.click_count() == 2 {
                    AppState::get(cx)
                        .settings
                        .clone()
                        .update(cx, |settings, cx| {
                            settings.update(cx, |settings| settings.contexts_height = None)
                        });
                }
            });
        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::panel())
            .on_drag_move(cx.listener(|this, event, _, cx| this.resize(event, cx)))
            .child(
                gpui::canvas(
                    move |bounds, _, cx| {
                        this.update(cx, |this, cx| {
                            if this.height != bounds.size.height {
                                this.height = bounds.size.height;
                                cx.notify();
                            }
                        })
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .child(
                div()
                    .relative()
                    .flex_none()
                    .max_h(most)
                    .when_some(saved.filter(|_| open), |this, height| this.h(px(height)))
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .id("contexts-list")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .restrict_scroll_to_axis()
                            .track_scroll(&self.contexts_scroll)
                            .py_1p5()
                            .children(contexts),
                    )
                    .child(scrollbar(
                        &self.contexts_scroll,
                        &self.contexts_bar,
                        Axis::Vertical,
                    )),
            )
            .child(
                div()
                    .relative()
                    .flex_none()
                    .h(px(1.))
                    .bg(theme::border())
                    .when(open, |this| this.child(gpui::deferred(divider))),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(
                        uniform_list("nav", self.nav.len(), cx.processor(Self::render_nav))
                            .track_scroll(&self.nav_scroll)
                            .one_way_scroll()
                            .size_full()
                            .py_1p5(),
                    )
                    .child(scrollbar(
                        &self.nav_scroll.0.borrow().base_handle,
                        &self.nav_bar,
                        Axis::Vertical,
                    )),
            )
    }
}
