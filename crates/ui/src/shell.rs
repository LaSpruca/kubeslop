//! The window: title bar, sidebar, workspace, status bar, and getting from one place to
//! another.

use std::rc::Rc;

use gpui::{
    App, Bounds, Context, DragMoveEvent, Entity, EntityId, FocusHandle, Focusable, Global,
    IntoElement, ParentElement, Pixels, Render, Styled, TitlebarOptions, Window, WindowAppearance,
    WindowBounds, WindowControlArea, WindowHandle, WindowOptions, actions, div, point, prelude::*,
    px, size,
};
use services_api::{Kind, ObjectRef, ServicesHandle};

use crate::{
    assets::{self, IconName},
    components::{Icon, NoPreview, menu, tooltip},
    nav::Destination,
    overlays::{self, Overlays},
    picker::{Picker, PickerItem},
    stores::{AppState, resources::ListKey, settings::Host},
    theme::{self, Appearance},
    views::{
        clusters::{self, Clusters},
        create_view, data_view,
        extensions_page::{self, ExtensionsPage},
        filter_bar::{Filter, Filters},
        helm_release_view::{self, HelmReleaseView},
        logs_view,
        notifications::{CloseDrawer, NotificationDrawer},
        object_view::{self, ObjectView},
        port_forward,
        resource_table::{self, ResourceTable},
        sidebar::Sidebar,
        terminal_view, yaml_view,
    },
    workspace::{self, Workspace},
};

actions!(app, [OpenPalette, ToggleNotifications, Quit]);

const TITLE_BAR_HEIGHT: Pixels = px(38.);
const STATUS_BAR_HEIGHT: Pixels = px(24.);
const SIDEBAR_WIDTH: f32 = 260.;

pub struct Shell {
    workspace: Entity<Workspace>,
    sidebar: Entity<Sidebar>,
    overlays: Entity<Overlays>,
    drawer: Option<Entity<NotificationDrawer>>,
    focus_handle: FocusHandle,
}

struct Navigator {
    shell: Entity<Shell>,
    workspace: Entity<Workspace>,
}

impl Global for Navigator {}

#[derive(Clone)]
struct SidebarDrag;

/// Registers everything the interface needs. Call once, before opening a window.
pub fn init(services: ServicesHandle, host: Rc<dyn Host>, cx: &mut App) {
    assets::load_fonts(cx);
    editor::bind_keys(cx);
    menu::bind_keys(cx);
    overlays::bind_keys(cx);
    workspace::bind_keys(cx);
    resource_table::bind_keys(cx);
    terminal_view::bind_keys(cx);
    logs_view::bind_keys(cx);
    yaml_view::bind_keys(cx);
    data_view::bind_keys(cx);
    create_view::bind_keys(cx);
    editor::bind(
        cx,
        None,
        vec![
            ("secondary-k", Box::new(OpenPalette)),
            ("secondary-shift-n", Box::new(ToggleNotifications)),
            ("secondary-q", Box::new(Quit)),
        ],
    );
    editor::set_clipboard_refused_handler(cx, paste_refused);
    AppState::init(services, host, cx);
}

/// Browsers let a page read the clipboard only in their own time, and may ask first.
fn paste_refused(error: gpui::ClipboardReadError, cx: &mut App) {
    let body = match error {
        gpui::ClipboardReadError::UnsupportedContent => "There is no text to paste.",
        gpui::ClipboardReadError::Unavailable | gpui::ClipboardReadError::Denied(_) => {
            "The browser did not let kubeslop read the clipboard. Pasting with the keyboard still \
             works."
        }
    };
    let notifications = AppState::get(cx).notifications.clone();
    notifications.update(cx, |notifications, cx| {
        notifications.push(services_api::Tone::Warning, "Could not paste", body, cx)
    });
}

/// Linux desktops find the icon of a window by looking for a desktop file of this name, so it has
/// to match the one in `packaging/linux`.
pub const APP_ID: &str = "nz.laspruca.Kubeslop";

pub fn window_options(cx: &App) -> WindowOptions {
    let bounds = Bounds::centered(None, size(px(1360.), px(860.)), cx);
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        window_min_size: Some(size(px(720.), px(420.))),
        titlebar: Some(TitlebarOptions {
            title: Some("kubeslop".into()),
            appears_transparent: true,
            traffic_light_position: Some(point(px(12.), px(12.))),
        }),
        app_id: Some(APP_ID.into()),
        ..Default::default()
    }
}

pub fn open_window(cx: &mut App) -> gpui::Task<anyhow::Result<WindowHandle<Shell>>> {
    cx.open_window(window_options(cx), |window, cx| {
        cx.new(|cx| Shell::new(window, cx))
    })
}

/// Every kind any selected cluster serves.
pub fn kinds(cx: &App) -> Vec<Kind> {
    let state = AppState::get(cx);
    let contexts = state.contexts.read(cx);
    // Helm's releases are shown by the Helm extension, which can be taken away.
    let helm = state.extensions.read(cx).has(services_api::HELM_EXTENSION);
    let mut kinds: Vec<Kind> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for id in contexts.selected(cx) {
        for kind in contexts.kinds(&id).iter() {
            if kind.id.is_helm_release() && !helm {
                continue;
            }
            if seen.insert((kind.id.group.clone(), kind.id.plural.clone())) {
                kinds.push(kind.clone());
            }
        }
    }
    kinds
}

pub fn workspace(cx: &App) -> Entity<Workspace> {
    cx.global::<Navigator>().workspace.clone()
}

/// Opens an object in a tab, or goes to the one it already has.
pub fn open_object(
    object: ObjectRef,
    window: &mut Window,
    cx: &mut App,
) -> Option<Entity<ObjectView>> {
    if object.kind.is_helm_release() {
        open_release(object, None, window, cx);
        return None;
    }
    let workspace = self::workspace(cx);
    let key = object_view::key(&object);
    workspace.update(cx, |workspace, cx| {
        workspace.open(&key, window, cx, |window, cx| {
            cx.new(|cx| ObjectView::new(object, window, cx))
        });
        workspace.active_item(cx)?.view().downcast().ok()
    })
}

/// Opens an object from within a view. That waits for the view to finish what it is doing,
/// because opening a tab looks at every open view, and one that is being updated can't be read.
pub fn show_object(object: ObjectRef, window: &mut Window, cx: &mut App) {
    window.defer(cx, move |window, cx| {
        open_object(object, window, cx);
    });
}

/// Like `show_object`, for something picked from a list, which stays in view.
pub fn show_object_beside(list: EntityId, object: ObjectRef, window: &mut Window, cx: &mut App) {
    window.defer(cx, move |window, cx| {
        if object.kind.is_helm_release() {
            return open_release(object, Some(list), window, cx);
        }
        let key = object_view::key(&object);
        workspace(cx).update(cx, |workspace, cx| {
            workspace.open_beside(list, &key, window, cx, |window, cx| {
                cx.new(|cx| ObjectView::new(object, window, cx))
            })
        });
    });
}

/// A Helm release has a view of its own, as it isn't an object the cluster serves.
fn open_release(object: ObjectRef, beside: Option<EntityId>, window: &mut Window, cx: &mut App) {
    let key = helm_release_view::key(&object);
    let build =
        |window: &mut Window, cx: &mut App| cx.new(|cx| HelmReleaseView::new(object, window, cx));
    workspace(cx).update(cx, |workspace, cx| match beside {
        Some(list) => workspace.open_beside(list, &key, window, cx, build),
        None => workspace.open(&key, window, cx, build),
    });
}

/// Like `show_object_beside`, on one of the object's tabs, such as "Shell".
pub fn show_object_tab_beside(
    list: EntityId,
    object: ObjectRef,
    tab: &'static str,
    window: &mut Window,
    cx: &mut App,
) {
    window.defer(cx, move |window, cx| {
        let key = object_view::key(&object);
        let view = workspace(cx).update(cx, |workspace, cx| {
            workspace.open_beside(list, &key, window, cx, |window, cx| {
                cx.new(|cx| ObjectView::new(object, window, cx))
            });
            workspace
                .active_item(cx)?
                .view()
                .downcast::<ObjectView>()
                .ok()
        });
        if let Some(view) = view {
            object_view::show_tab(&view, tab, window, cx);
        }
    });
}

/// Goes to a list, replacing its filters when some are given.
pub fn open_list(key: ListKey, chips: Option<Vec<Filter>>, window: &mut Window, cx: &mut App) {
    navigate(Destination::List(key.clone()), false, window, cx);
    if let Some(chips) = chips
        && let Some(item) = cx.global::<Navigator>().workspace.read(cx).active_item(cx)
        && let Ok(table) = item.view().downcast::<ResourceTable>()
    {
        let filters = Filters {
            chips,
            ..Filters::default()
        };
        table.update(cx, |table, cx| table.set_filters(filters, cx));
    }
}

/// Browsing reuses the tab that shows a list, the way a file tree reuses a preview, unless the
/// user asks for a new one.
pub fn navigate(to: Destination, new_tab: bool, window: &mut Window, cx: &mut App) {
    let workspace = self::workspace(cx);
    let key = match &to {
        Destination::Clusters => clusters::KEY.to_string(),
        Destination::Extensions => extensions_page::KEY.to_string(),
        Destination::List(key) => resource_table::key(key),
    };
    if workspace.update(cx, |workspace, cx| workspace.go_to(&key, window, cx)) {
        return;
    }
    let store = workspace.read(cx);
    let reuse = store
        .active_item(cx)
        .filter(|item| item.is_list(cx))
        .or_else(|| {
            store
                .panes()
                .iter()
                .flat_map(|pane| pane.read(cx).items().cloned().collect::<Vec<_>>())
                .find(|item| item.is_list(cx))
        })
        .filter(|_| !new_tab);
    let filters = reuse
        .as_ref()
        .and_then(|item| item.view().downcast::<ResourceTable>().ok())
        .map(|table| table.read(cx).filters(cx).carried_over())
        .unwrap_or_default();
    workspace.update(cx, |workspace, cx| match (reuse, to) {
        (Some(old), Destination::Clusters) => {
            let item = Rc::new(cx.new(Clusters::new));
            workspace.replace(old.id(), item, window, cx);
        }
        (Some(old), Destination::List(key)) => {
            let item = Rc::new(cx.new(|cx| ResourceTable::new(key, filters, window, cx)));
            workspace.replace(old.id(), item, window, cx);
        }
        (None, Destination::Clusters) => {
            workspace.open(&key, window, cx, |_, cx| cx.new(Clusters::new))
        }
        (Some(old), Destination::Extensions) => {
            let item = Rc::new(cx.new(|cx| ExtensionsPage::new(window, cx)));
            workspace.replace(old.id(), item, window, cx);
        }
        (None, Destination::Extensions) => workspace.open(&key, window, cx, |window, cx| {
            cx.new(|cx| ExtensionsPage::new(window, cx))
        }),
        (None, Destination::List(list)) => workspace.open(&key, window, cx, |window, cx| {
            cx.new(|cx| ResourceTable::new(list, filters, window, cx))
        }),
    });
}

/// Opens the drawer, for problems with something the user just did.
pub fn show_notifications(window: &mut Window, cx: &mut App) {
    let shell = cx.global::<Navigator>().shell.clone();
    shell.update(cx, |shell, cx| {
        if shell.drawer.is_none() {
            shell.toggle_notifications(window, cx);
        }
    });
}

impl Shell {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let workspace = cx.new(|cx| Workspace::new(window, cx));
        let sidebar = cx.new(Sidebar::new);
        let overlays = Overlays::init(cx);
        cx.set_global(Navigator {
            shell: cx.entity(),
            workspace: workspace.clone(),
        });
        let state = AppState::get(cx).clone();
        cx.observe(&state.notifications, |_, _, cx| cx.notify())
            .detach();
        cx.observe(&state.resources, |_, _, cx| cx.notify())
            .detach();
        cx.observe_in(&state.settings, window, |_, _, window, cx| {
            apply_theme(window, cx);
            cx.notify()
        })
        .detach();
        cx.observe_window_appearance(window, |_, window, cx| apply_theme(window, cx))
            .detach();
        apply_theme(window, cx);
        cx.observe(&state.forwards, |_, _, cx| cx.notify()).detach();
        cx.observe(&state.capabilities, |_, _, cx| cx.notify())
            .detach();
        cx.observe(&workspace, |this, _, cx| this.sync_sidebar(cx))
            .detach();
        // The active pane changes tabs without its workspace knowing.
        cx.on_focus_in(&workspace.focus_handle(cx), window, |this, _, cx| {
            this.sync_sidebar(cx)
        })
        .detach();
        window
            .spawn(cx, async move |cx| {
                cx.update(|window, cx| {
                    navigate(Destination::List(ListKey::Workloads), true, window, cx)
                })
            })
            .detach();
        Self {
            workspace,
            sidebar,
            overlays,
            drawer: None,
            focus_handle: cx.focus_handle(),
        }
    }

    fn sync_sidebar(&mut self, cx: &mut Context<Self>) {
        let current = self.workspace.read(cx).active_item(cx).and_then(|item| {
            let key = item.key(cx);
            if key == clusters::KEY {
                return Some(Destination::Clusters);
            }
            if key == extensions_page::KEY {
                return Some(Destination::Extensions);
            }
            let list = key.strip_prefix("list:")?;
            Some(Destination::List(match list.split_once('/') {
                Some((group, plural)) => ListKey::kind(group, plural),
                None => ListKey::Workloads,
            }))
        });
        self.sidebar
            .update(cx, |sidebar, cx| sidebar.set_current(current, cx));
    }

    fn toggle_notifications(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.drawer.take().is_some() {
            AppState::get(cx)
                .notifications
                .clone()
                .update(cx, |store, cx| store.mark_read(cx));
        } else {
            let drawer = cx.new(NotificationDrawer::new);
            cx.subscribe_in(&drawer, window, |this, _, _: &CloseDrawer, window, cx| {
                this.toggle_notifications(window, cx)
            })
            .detach();
            self.drawer = Some(drawer);
        }
        cx.notify();
    }

    fn open_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.overlays.read(cx).has_dialog() {
            return;
        }
        let items = palette_items(cx);
        let picker = cx.new(|cx| {
            Picker::new(
                "Go to a resource, kind, context or action…",
                620.,
                items,
                window,
                cx,
            )
        });
        overlays::show_dialog(picker, window, cx);
    }

    fn render_title_bar(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let unread = AppState::get(cx).notifications.read(cx).unread();
        let forwards = AppState::get(cx).forwards.read(cx).list().len();
        let room_for_buttons = AppState::get(cx).host.draws_title_bar() && !window.is_fullscreen();
        // The fonts that ship with the app have no ⌘, and a browser offers no others.
        let native = !cfg!(target_family = "wasm");
        let mac = cx.platform_info().os == gpui::OperatingSystem::Mac;
        div()
            .id("title-bar")
            .flex_none()
            .h(TITLE_BAR_HEIGHT)
            .flex()
            .items_center()
            .gap_3()
            .px_3()
            .when(room_for_buttons && cfg!(target_os = "macos"), |this| {
                this.pl(px(80.))
            })
            .bg(theme::panel())
            .border_b_1()
            .border_color(theme::border())
            .when(room_for_buttons, |this| {
                this.window_control_area(WindowControlArea::Drag)
                    .on_click(|event, window, _| {
                        if event.click_count() == 2 {
                            window.titlebar_double_click()
                        }
                    })
            })
            .child(
                div()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child("kubeslop"),
            )
            .child(
                div()
                    .id("palette")
                    .occlude()
                    .mx_auto()
                    .w(px(460.))
                    .h(px(26.))
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_2p5()
                    .rounded_md()
                    .border_1()
                    .border_color(theme::border())
                    .bg(theme::background())
                    .text_color(theme::faint())
                    .cursor_pointer()
                    .hover(|this| this.border_color(theme::faint()))
                    .child(Icon::new(IconName::Search).size(13.).color(theme::faint()))
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .child("Go to resource, kind, context or action…"),
                    )
                    .child(
                        div()
                            .px_1p5()
                            .rounded_sm()
                            .border_1()
                            .border_color(theme::border())
                            .text_size(px(11.))
                            .text_color(theme::muted())
                            .child(if mac && native {
                                "⌘K"
                            } else if mac {
                                "Cmd K"
                            } else {
                                "Ctrl K"
                            }),
                    )
                    .on_click(cx.listener(|this, _, window, cx| this.open_palette(window, cx))),
            )
            .when(port_forward::allowed(cx), |this| {
                this.child(
                    div()
                        .id("forwards")
                        .debug_selector(|| "port forwards".into())
                        .occlude()
                        .flex_none()
                        .p_1p5()
                        .rounded_md()
                        .border_1()
                        .border_color(theme::border())
                        .bg(theme::raised())
                        .cursor_pointer()
                        .hover(|this| this.border_color(theme::faint()))
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(Icon::new(IconName::Network).size(14.))
                        .when(forwards > 0, |this| {
                            this.child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(theme::text())
                                    .child(forwards.to_string()),
                            )
                        })
                        .child(
                            Icon::new(IconName::ChevronDown)
                                .size(10.)
                                .color(theme::faint()),
                        )
                        .tooltip(tooltip("Port forwards"))
                        .on_click(|event, window, cx| {
                            let position = event.position() + point(px(-340.), px(14.));
                            port_forward::show_panel(position, window, cx)
                        }),
                )
            })
            .child(
                div()
                    .id("bell")
                    .occlude()
                    .relative()
                    .flex_none()
                    .p_1p5()
                    .rounded_md()
                    .border_1()
                    .border_color(theme::border())
                    .bg(theme::raised())
                    .cursor_pointer()
                    .hover(|this| this.border_color(theme::faint()))
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(Icon::new(IconName::Bell).size(14.))
                    // Inside the button rather than over its corner: the button sits in the
                    // window's corner, which is rounded and cuts off anything poking out.
                    .when(unread > 0, |this| {
                        this.border_color(theme::accent()).child(
                            div()
                                .h(px(15.))
                                .min_w(px(15.))
                                .px_1()
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded_full()
                                .bg(theme::accent())
                                .text_size(px(10.))
                                .text_color(theme::on_accent())
                                .child(unread.to_string()),
                        )
                    })
                    .tooltip(tooltip("Notifications"))
                    .on_click(
                        cx.listener(|this, _, window, cx| this.toggle_notifications(window, cx)),
                    ),
            )
    }

    fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let state = AppState::get(cx);
        let mut objects = 0;
        let mut loading = false;
        for list in state.resources.read(cx).open_lists() {
            objects += list.read(cx).len();
            loading |= list.read(cx).is_loading();
        }
        let settings_error = state.settings.read(cx).unreadable.clone();
        div()
            .flex_none()
            .h(STATUS_BAR_HEIGHT)
            .flex()
            .items_center()
            .gap_4()
            .px_3()
            .bg(theme::panel())
            .border_t_1()
            .border_color(theme::border())
            .text_size(px(11.))
            .text_color(theme::muted())
            .children(settings_error.map(|error| {
                div().text_color(theme::warning()).child(format!(
                    "Settings could not be read, so changes are not saved: {error}"
                ))
            }))
            .child(div().flex_1())
            .when(loading, |this| this.child("Loading…"))
            .child(match objects {
                1 => "Watching 1 object".to_string(),
                objects => format!("Watching {objects} objects"),
            })
    }
}

/// Takes the colours the settings ask for, or the ones the system has, and redraws with them.
fn apply_theme(window: &Window, cx: &mut App) {
    let light = match AppState::get(cx).settings.read(cx).get().theme {
        Appearance::System => matches!(
            window.appearance(),
            WindowAppearance::Light | WindowAppearance::VibrantLight
        ),
        Appearance::Light => true,
        Appearance::Dark => false,
    };
    if theme::set_light(light) {
        let style = if light {
            editor::EditorStyle::light()
        } else {
            editor::EditorStyle::dark()
        };
        style.set(cx);
        // Views drawn once and kept are drawn again too.
        cx.refresh_windows();
    }
}

fn theme_items(cx: &App) -> impl Iterator<Item = PickerItem> {
    let state = AppState::get(cx);
    [
        (
            Appearance::System,
            "Theme: match the system",
            IconName::Laptop,
        ),
        (Appearance::Light, "Theme: light", IconName::Sun),
        (Appearance::Dark, "Theme: dark", IconName::Moon),
    ]
    .into_iter()
    .map(move |(appearance, label, icon)| {
        let settings = state.settings.clone();
        PickerItem {
            label: label.into(),
            detail: "Action".into(),
            icon: Some(icon),
            handler: Rc::new(move |_, cx| {
                settings.update(cx, |settings, cx| {
                    settings.update(cx, |settings| settings.theme = appearance)
                })
            }),
            ticked: Some(Rc::new({
                let settings = state.settings.clone();
                move |cx: &App| settings.read(cx).get().theme == appearance
            })),
        }
    })
}

fn palette_items(cx: &App) -> Vec<PickerItem> {
    let state = AppState::get(cx);
    let contexts = state.contexts.read(cx);
    let mut items = Vec::new();
    let mut kinds_seen = Vec::new();
    let mut folders = crate::nav::folders(&kinds(cx));
    folders.reverse();
    while let Some(folder) = folders.pop() {
        for entry in folder.entries {
            kinds_seen.push((folder.label.clone(), folder.icon, entry));
        }
        folders.extend(folder.folders.into_iter().rev());
    }
    for (folder, icon, entry) in kinds_seen {
        items.push(PickerItem {
            label: entry.label.to_string().into(),
            detail: folder.to_string().into(),
            icon: Some(icon),
            handler: Rc::new(move |window, cx| {
                navigate(entry.destination.clone(), false, window, cx)
            }),
            ticked: None,
        });
    }
    for context in contexts.list(cx).filter(|context| !context.hidden) {
        let id = context.id.clone();
        let store = state.contexts.clone();
        items.push(PickerItem {
            label: contexts.label(&id, cx).into(),
            detail: "Work in this context".into(),
            icon: Some(IconName::Contexts),
            handler: Rc::new(move |_, cx| store.update(cx, |store, cx| store.solo(&id, cx))),
            ticked: None,
        });
    }
    items.push(PickerItem {
        label: "Show notifications".into(),
        detail: "Action".into(),
        icon: Some(IconName::Bell),
        handler: Rc::new(show_notifications),
        ticked: None,
    });
    let store = state.contexts.clone();
    items.push(PickerItem {
        label: "Reload contexts".into(),
        detail: "Action".into(),
        icon: Some(IconName::Restart),
        handler: Rc::new(move |_, cx| store.update(cx, |store, cx| store.reload(cx))),
        ticked: None,
    });
    items.extend(theme_items(cx));
    let mut seen = std::collections::HashSet::new();
    for list in state.resources.read(cx).open_lists() {
        for entry in list.read(cx).entries() {
            let row = entry.row;
            if !seen.insert((row.object.context.clone(), row.uid.clone())) {
                continue;
            }
            let object = row.object.clone();
            let place = if object.namespace.is_empty() {
                contexts.label(&object.context, cx)
            } else {
                format!(
                    "{} · {}",
                    object.namespace,
                    contexts.label(&object.context, cx)
                )
            };
            items.push(PickerItem {
                label: object.name.to_string().into(),
                detail: format!("{} · {place}", object.kind_name).into(),
                icon: None,
                handler: Rc::new(move |window, cx| show_object(object.clone(), window, cx)),
                ticked: None,
            });
        }
    }
    items
}

impl Focusable for Shell {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let viewport = window.viewport_size();
        let width = AppState::get(cx)
            .settings
            .read(cx)
            .get()
            .sidebar_width
            .unwrap_or(SIDEBAR_WIDTH)
            .clamp(180., (viewport.width.as_f32() * 0.5).max(180.));
        let set_width = |width: Option<f32>, cx: &mut App| {
            AppState::get(cx)
                .settings
                .clone()
                .update(cx, |settings, cx| {
                    settings.update(cx, |settings| settings.sidebar_width = width)
                })
        };
        let divider = div()
            .id("sidebar-divider")
            .absolute()
            .top_0()
            .bottom_0()
            .left(px(-4.))
            .w(px(9.))
            .cursor_col_resize()
            .occlude()
            .on_drag(SidebarDrag, |_, _, _, cx| cx.new(|_| NoPreview))
            .on_click(move |event, _, cx| {
                if event.click_count() == 2 {
                    set_width(None, cx)
                }
            });
        let drawer = self.drawer.clone().map(|drawer| {
            gpui::deferred(
                div()
                    .absolute()
                    .top(TITLE_BAR_HEIGHT)
                    .right_0()
                    .bottom(STATUS_BAR_HEIGHT)
                    .w(px(360.))
                    .child(drawer),
            )
            .with_priority(1)
        });
        let title_bar = self.render_title_bar(window, cx);
        let status_bar = self.render_status_bar(cx);
        div()
            .id("shell")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .key_context("Shell")
            .track_focus(&self.focus_handle)
            .bg(theme::background())
            .font_family(theme::SANS)
            .text_size(px(13.))
            .line_height(px(18.))
            .text_color(theme::text())
            .on_action(
                cx.listener(|this, _: &OpenPalette, window, cx| this.open_palette(window, cx)),
            )
            .on_action(cx.listener(|this, _: &ToggleNotifications, window, cx| {
                this.toggle_notifications(window, cx)
            }))
            .child(title_bar)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .on_drag_move(move |event: &DragMoveEvent<SidebarDrag>, _, cx| {
                        let width = event.event.position.x - event.bounds.left();
                        let most = (event.bounds.size.width * 0.5).max(px(180.));
                        set_width(Some(width.clamp(px(180.), most).as_f32()), cx)
                    })
                    .child(
                        div()
                            .flex_none()
                            .w(px(width))
                            .h_full()
                            .child(self.sidebar.clone().cached(crate::components::kept())),
                    )
                    .child(
                        div()
                            .relative()
                            .flex_none()
                            .w(px(1.))
                            .h_full()
                            .bg(theme::border())
                            .child(gpui::deferred(divider)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .child(self.workspace.clone()),
                    ),
            )
            .child(status_bar)
            .children(drawer)
            .child(self.overlays.clone())
    }
}

/// Saves anything still waiting to be written. Call when the application is closing.
pub fn flush(cx: &mut App) {
    let settings = AppState::get(cx).settings.clone();
    settings.update(cx, |settings, _| {
        if settings.has_unsaved_changes() {
            settings.save_now()
        }
    });
}

/// Opens the window and ties the application's life to it.
pub fn run(cx: &mut App) {
    cx.on_action(|_: &Quit, cx| cx.quit());
    cx.on_app_quit(|cx| {
        flush(cx);
        async {}
    })
    .detach();
    cx.on_window_closed(|cx, _| {
        if cx.windows().is_empty() {
            cx.quit();
        }
    })
    .detach();
    let window = open_window(cx);
    cx.spawn(async move |cx| match window.await {
        Ok(_) => cx.update(|cx| cx.activate(true)),
        Err(error) => {
            log::error!("could not open a window: {error:#}");
            cx.update(|cx| cx.quit());
        }
    })
    .detach();
}
