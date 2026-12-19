use std::rc::Rc;

use gpui::{
    AnyView, App, Axis, Context, DragMoveEvent, Entity, EntityId, EventEmitter, FocusHandle,
    Focusable, IntoElement, ParentElement, Render, ScrollHandle, SharedString, Styled, Window, div,
    point, prelude::*, px, relative,
};

use super::tree::Side;
use crate::{
    assets::IconName,
    components::{DragPreview, Icon, IconButton, MenuItem, ScrollbarState, scrollbar, tooltip},
    overlays, theme,
};

/// Anything that can be in a tab.
pub trait Item: Focusable + Render + Sized {
    fn title(&self, cx: &App) -> SharedString;

    /// A short word that tells apart items with similar titles.
    fn tag(&self, _cx: &App) -> Option<SharedString> {
        None
    }

    fn tooltip(&self, cx: &App) -> SharedString {
        self.title(cx)
    }

    /// Opening something with the same key goes to the existing tab.
    fn key(&self, cx: &App) -> String;

    fn has_unsaved_changes(&self, _cx: &App) -> bool {
        false
    }

    /// Whether this is for finding objects rather than for working on one.
    fn is_list(&self) -> bool {
        false
    }
}

pub trait ItemHandle {
    fn id(&self) -> EntityId;
    fn view(&self) -> AnyView;
    fn title(&self, cx: &App) -> SharedString;
    fn tag(&self, cx: &App) -> Option<SharedString>;
    fn tooltip(&self, cx: &App) -> SharedString;
    fn key(&self, cx: &App) -> String;
    fn has_unsaved_changes(&self, cx: &App) -> bool;
    fn is_list(&self, cx: &App) -> bool;
    fn focus_handle(&self, cx: &App) -> FocusHandle;
    /// Redraws the pane when the item changes, since its title may have too.
    fn observe(&self, cx: &mut Context<Pane>) -> gpui::Subscription;
}

impl<T: Item> ItemHandle for Entity<T> {
    fn id(&self) -> EntityId {
        self.entity_id()
    }

    fn view(&self) -> AnyView {
        self.clone().into()
    }

    fn title(&self, cx: &App) -> SharedString {
        self.read(cx).title(cx)
    }

    fn tag(&self, cx: &App) -> Option<SharedString> {
        self.read(cx).tag(cx)
    }

    fn tooltip(&self, cx: &App) -> SharedString {
        self.read(cx).tooltip(cx)
    }

    fn key(&self, cx: &App) -> String {
        self.read(cx).key(cx)
    }

    fn has_unsaved_changes(&self, cx: &App) -> bool {
        self.read(cx).has_unsaved_changes(cx)
    }

    fn is_list(&self, cx: &App) -> bool {
        self.read(cx).is_list()
    }

    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.read(cx).focus_handle(cx)
    }

    fn observe(&self, cx: &mut Context<Pane>) -> gpui::Subscription {
        let mut last = (self.title(cx), self.has_unsaved_changes(cx));
        cx.observe(self, move |_, item, cx| {
            let now = (item.title(cx), item.has_unsaved_changes(cx));
            if now != last {
                last = now;
                cx.notify();
            }
        })
    }
}

pub type BoxedItem = Rc<dyn ItemHandle>;

/// What is being dragged: one tab, or the whole pane by its handle.
#[derive(Clone)]
pub struct DraggedTabs {
    pub from: Entity<Pane>,
    pub item: Option<EntityId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Drop {
    Into { index: Option<usize> },
    Beside(Side),
}

pub enum PaneEvent {
    Focused,
    /// The last tab closed.
    Empty,
    Dropped {
        tabs: DraggedTabs,
        at: Drop,
    },
    /// Moves the active tab into a new pane.
    Split(Side),
    /// Puts this pane's tabs into its neighbour.
    Join,
}

pub struct Pane {
    items: Vec<(BoxedItem, gpui::Subscription)>,
    active: usize,
    focus_handle: FocusHandle,
    drop: Option<Drop>,
    strip: ScrollHandle,
    strip_bar: ScrollbarState,
    /// Set by the workspace.
    pub is_active: bool,
    pub is_only: bool,
}

impl EventEmitter<PaneEvent> for Pane {}

impl Focusable for Pane {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Pane {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus_handle = cx.focus_handle();
        cx.on_focus_in(&focus_handle, window, |_, _, cx| {
            cx.emit(PaneEvent::Focused)
        })
        .detach();
        Self {
            items: Vec::new(),
            active: 0,
            focus_handle,
            drop: None,
            strip: ScrollHandle::new(),
            strip_bar: ScrollbarState::default(),
            is_active: false,
            is_only: true,
        }
    }

    pub fn items(&self) -> impl Iterator<Item = &BoxedItem> {
        self.items.iter().map(|(item, _)| item)
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn active_item(&self) -> Option<&BoxedItem> {
        self.items.get(self.active).map(|(item, _)| item)
    }

    pub fn index_of(&self, id: EntityId) -> Option<usize> {
        self.items().position(|item| item.id() == id)
    }

    pub fn add(&mut self, item: BoxedItem, index: Option<usize>, cx: &mut Context<Self>) {
        let index = index.unwrap_or(self.active + 1).min(self.items.len());
        let subscription = item.observe(cx);
        self.items.insert(index, (item, subscription));
        self.active = index;
        self.strip.scroll_to_item(index);
        cx.notify();
    }

    pub fn activate(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index < self.items.len() {
            self.active = index;
            self.strip.scroll_to_item(index);
            self.focus_active(window, cx);
            cx.notify();
        }
    }

    pub fn focus_active(&self, window: &mut Window, cx: &mut Context<Self>) {
        match self.active_item() {
            Some(item) => window.focus(&item.focus_handle(cx), cx),
            None => window.focus(&self.focus_handle, cx),
        }
    }

    pub fn step(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let count = self.items.len();
        if count > 1 {
            let step = if forward { 1 } else { count - 1 };
            self.activate((self.active + step) % count, window, cx);
        }
    }

    /// Takes a tab out without closing what is in it.
    pub fn take(&mut self, id: EntityId, cx: &mut Context<Self>) -> Option<BoxedItem> {
        let index = self.index_of(id)?;
        let (item, _) = self.items.remove(index);
        if self.active > index || self.active >= self.items.len() {
            self.active = self.active.saturating_sub(1);
        }
        cx.notify();
        Some(item)
    }

    /// Swaps the contents of a tab, as when the sidebar shows another kind.
    pub fn replace(&mut self, id: EntityId, item: BoxedItem, cx: &mut Context<Self>) {
        if let Some(index) = self.index_of(id) {
            let subscription = item.observe(cx);
            self.items[index] = (item, subscription);
            self.active = index;
            cx.notify();
        }
    }

    pub fn close(&mut self, id: EntityId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = self.items().find(|item| item.id() == id) else {
            return;
        };
        if item.has_unsaved_changes(cx) {
            let title = format!("Discard changes to {}?", item.title(cx));
            let pane = cx.entity();
            overlays::confirm(
                title,
                "Your edits have not been applied to the cluster.",
                "Discard",
                window,
                cx,
                move |window, cx| pane.update(cx, |pane, cx| pane.close_now(id, window, cx)),
            );
        } else {
            self.close_now(id, window, cx);
        }
    }

    fn close_now(&mut self, id: EntityId, window: &mut Window, cx: &mut Context<Self>) {
        let was_focused = self.focus_handle.contains_focused(window, cx);
        self.take(id, cx);
        if self.items.is_empty() {
            cx.emit(PaneEvent::Empty);
        } else if was_focused {
            self.focus_active(window, cx);
        }
    }

    pub fn close_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.active_item().map(|item| item.id()) {
            self.close(id, window, cx);
        }
    }

    /// Closes everything that can go without asking.
    fn close_others(&mut self, keep: EntityId, window: &mut Window, cx: &mut Context<Self>) {
        let ids: Vec<_> = self
            .items()
            .filter(|item| item.id() != keep && !item.has_unsaved_changes(cx))
            .map(|item| item.id())
            .collect();
        for id in ids {
            self.close_now(id, window, cx);
        }
    }

    /// Whether dropping `tabs` here, at `at`, would change anything. `me` is this pane's id. A
    /// drop that changes nothing isn't offered: no highlight, and letting go leaves things be.
    pub fn drop_moves(&self, me: EntityId, tabs: &DraggedTabs, at: Drop) -> bool {
        if tabs.from.entity_id() != me {
            return true;
        }
        let current = tabs.item.and_then(|id| self.index_of(id));
        match (at, current) {
            // The whole pane, onto itself.
            (_, None) => false,
            (Drop::Beside(_), Some(_)) => self.items.len() > 1,
            (Drop::Into { index: None }, Some(_)) => false,
            (Drop::Into { index: Some(index) }, Some(current)) => {
                index.min(self.items.len() - 1) != current
            }
        }
    }

    fn drag_over(&mut self, event: &DragMoveEvent<DraggedTabs>, cx: &mut Context<Self>) {
        let position = event.event.position;
        let drop = event.bounds.contains(&position).then(|| {
            let size = event.bounds.size;
            let offset = position - event.bounds.origin;
            let (x, y) = (offset.x / size.width, offset.y / size.height);
            let edges = [
                (x, Side::Left),
                (1. - x, Side::Right),
                (y, Side::Up),
                (1. - y, Side::Down),
            ];
            let nearest = edges.into_iter().min_by(|a, b| a.0.total_cmp(&b.0));
            match nearest {
                Some((distance, side)) if distance < 0.25 => Drop::Beside(side),
                _ => Drop::Into { index: None },
            }
        });
        let tabs = event.drag(cx);
        let drop = drop.filter(|at| self.drop_moves(cx.entity_id(), tabs, *at));
        if drop != self.drop {
            self.drop = drop;
            cx.notify();
        }
    }

    fn dropped(&mut self, tabs: &DraggedTabs, at: Option<Drop>, cx: &mut Context<Self>) {
        self.drop = None;
        if let Some(at) = at {
            cx.emit(PaneEvent::Dropped {
                tabs: tabs.clone(),
                at,
            });
        }
        cx.notify();
    }

    fn open_menu(&mut self, event: &gpui::ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let pane = cx.entity();
        let split = |label: &'static str, icon, side, disabled| {
            let pane = pane.clone();
            MenuItem::new(label, icon, move |_, cx| {
                pane.update(cx, |_, cx| cx.emit(PaneEvent::Split(side)))
            })
            .disabled(disabled)
        };
        let alone = self.items.len() < 2;
        let mut items = vec![
            split("Split right", IconName::SplitRight, Side::Right, alone),
            split("Split down", IconName::SplitDown, Side::Down, alone),
            MenuItem::new("Join with next pane", IconName::Contexts, {
                let pane = pane.clone();
                move |_, cx| pane.update(cx, |_, cx| cx.emit(PaneEvent::Join))
            })
            .disabled(self.is_only),
        ];
        if let Some(active) = self.active_item().map(|item| item.id()) {
            items.push(MenuItem::Separator);
            let this = pane.clone();
            items.push(MenuItem::new(
                "Close tab",
                IconName::Close,
                move |window, cx| this.update(cx, |pane, cx| pane.close(active, window, cx)),
            ));
            let this = pane.clone();
            let others = MenuItem::plain("Close other tabs", move |window, cx| {
                this.update(cx, |pane, cx| pane.close_others(active, window, cx))
            });
            items.push(others.disabled(alone));
        }
        if self.items.len() > 1 {
            items.push(MenuItem::Separator);
            items.push(MenuItem::Header("Tabs".into()));
            for (index, item) in self.items().enumerate() {
                let pane = pane.clone();
                let action = MenuItem::plain(item.title(cx), move |window, cx| {
                    pane.update(cx, |pane, cx| pane.activate(index, window, cx))
                });
                items.push(action.checked(index == self.active));
            }
        }
        let position = event.position() + point(px(-200.), px(14.));
        overlays::show_menu(items, position, window, cx);
    }

    fn render_tab(
        &self,
        index: usize,
        item: &BoxedItem,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let id = item.id();
        let on = index == self.active;
        let title = item.title(cx);
        let unsaved = item.has_unsaved_changes(cx);
        let drag = DraggedTabs {
            from: cx.entity(),
            item: Some(id),
        };
        let underline = match (on, self.is_active) {
            (true, true) => theme::accent(),
            (true, false) => theme::faint(),
            _ => gpui::transparent_black(),
        };
        div()
            .id(("tab", id))
            .debug_selector({
                let title = title.clone();
                move || format!("tab {title}")
            })
            .group("tab")
            .relative()
            .flex_none()
            .flex()
            .items_center()
            .gap_2()
            .h_full()
            .pl_3()
            .pr_2()
            .border_r_1()
            .border_color(theme::border())
            .text_color(if on { theme::text() } else { theme::muted() })
            .when(on, |this| this.bg(theme::panel()))
            .hover(|this| this.text_color(theme::text()))
            .cursor_pointer()
            .children(item.tag(cx).map(|tag| {
                div()
                    .text_size(px(11.))
                    .text_color(theme::faint())
                    .child(tag)
            }))
            .child(div().max_w(px(260.)).truncate().child(title.clone()))
            .child(
                div()
                    .id("close")
                    .p(px(2.))
                    .rounded_sm()
                    .hover(|this| this.bg(theme::track()))
                    .child(if unsaved {
                        div()
                            .size(px(11.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(div().size(px(7.)).rounded_full().bg(theme::accent()))
                            .into_any_element()
                    } else {
                        Icon::new(IconName::Close)
                            .size(11.)
                            .color(theme::faint())
                            .into_any_element()
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.close(id, window, cx);
                    })),
            )
            .child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .bottom_0()
                    .h(px(2.))
                    .bg(underline),
            )
            .tooltip(tooltip(item.tooltip(cx)))
            .on_click(cx.listener(move |this, _, window, cx| this.activate(index, window, cx)))
            .on_aux_click(
                cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                    if event.is_middle_click() {
                        this.close(id, window, cx);
                    }
                }),
            )
            .on_drag(drag, move |_, _, _, cx| {
                cx.stop_propagation();
                cx.new(|_| DragPreview(title.clone()))
            })
            .drag_over::<DraggedTabs>({
                let pane = cx.weak_entity();
                move |this, tabs, _, cx| {
                    let at = Drop::Into { index: Some(index) };
                    match pane.upgrade().map(|pane| landing(&pane, tabs, at, cx)) {
                        Some(Some(Landing::Before)) => {
                            this.border_l_2().border_color(theme::accent())
                        }
                        Some(Some(Landing::After)) => {
                            this.border_r_2().border_color(theme::accent())
                        }
                        _ => this,
                    }
                }
            })
            .on_drop(cx.listener(move |this, tabs: &DraggedTabs, _, cx| {
                cx.stop_propagation();
                this.dropped(tabs, Some(Drop::Into { index: Some(index) }), cx);
            }))
            .into_any_element()
    }

    fn render_strip(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tabs: Vec<_> = self
            .items
            .iter()
            .enumerate()
            .map(|(index, (item, _))| self.render_tab(index, item, cx))
            .collect();
        let drag = DraggedTabs {
            from: cx.entity(),
            item: None,
        };
        let count = self.items.len();
        div()
            .flex_none()
            .h(px(32.))
            .flex()
            .bg(theme::background())
            .border_b_1()
            .border_color(theme::border())
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(
                        div()
                            .id("tabs")
                            .flex()
                            .size_full()
                            .overflow_x_scroll()
                            .track_scroll(&self.strip)
                            .children(tabs)
                            .child(
                                div()
                                    .id("end")
                                    .flex_1()
                                    .min_w(px(20.))
                                    .h_full()
                                    .drag_over::<DraggedTabs>({
                                        let pane = cx.weak_entity();
                                        move |this, tabs, _, cx| {
                                            let at = Drop::Into { index: Some(count) };
                                            let moves = pane.upgrade().is_some_and(|pane| {
                                                landing(&pane, tabs, at, cx).is_some()
                                            });
                                            if moves {
                                                this.border_l_2().border_color(theme::accent())
                                            } else {
                                                this
                                            }
                                        }
                                    })
                                    .on_drop(cx.listener(
                                        move |this, tabs: &DraggedTabs, _, cx| {
                                            let at = Drop::Into { index: Some(count) };
                                            this.dropped(tabs, Some(at), cx);
                                        },
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .absolute()
                            .left_0()
                            .right_0()
                            .bottom_0()
                            .h(px(7.))
                            .child(scrollbar(&self.strip, &self.strip_bar, Axis::Horizontal)),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap_0p5()
                    .px_1p5()
                    .border_l_1()
                    .border_color(theme::border())
                    .when(!self.is_only, |this| {
                        this.child(
                            div()
                                .id("grip")
                                .p(px(3.))
                                .rounded_sm()
                                .cursor_grab()
                                .hover(|this| this.bg(theme::raised()))
                                .child(Icon::new(IconName::Grip).size(14.).color(theme::faint()))
                                .tooltip(tooltip("Drag to move this pane"))
                                .on_drag(drag, move |_, _, _, cx| {
                                    let text = match count {
                                        1 => "1 tab".to_string(),
                                        count => format!("{count} tabs"),
                                    };
                                    cx.new(|_| DragPreview(text.into()))
                                }),
                        )
                    })
                    .child(
                        div().child(
                            IconButton::new("pane-menu", IconName::ChevronDown, "Pane options")
                                .size(13.)
                                .on_click(cx.listener(Self::open_menu)),
                        ),
                    ),
            )
    }
}

/// Which side of the tab under the mouse a dragged tab will end up on.
enum Landing {
    Before,
    After,
}

/// Where a tab dropped on `pane` at `at` would end up, or nothing if it wouldn't move.
fn landing(pane: &Entity<Pane>, tabs: &DraggedTabs, at: Drop, cx: &App) -> Option<Landing> {
    let pane_ref = pane.read(cx);
    if !pane_ref.drop_moves(pane.entity_id(), tabs, at) {
        return None;
    }
    let current = (tabs.from == *pane)
        .then(|| tabs.item.and_then(|id| pane_ref.index_of(id)))
        .flatten();
    match (at, current) {
        // It takes the place of the tab it is dropped on, which moves towards where it came from.
        (Drop::Into { index: Some(index) }, Some(current)) if current < index => {
            Some(Landing::After)
        }
        _ => Some(Landing::Before),
    }
}

impl Render for Pane {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // A drag can end anywhere, without this pane hearing of it.
        if !cx.has_active_drag() {
            self.drop = None;
        }
        let drop = self.drop;
        let highlight = drop.map(|drop| {
            let area = div()
                .absolute()
                .bg(theme::accent().opacity(0.18))
                .border_1()
                .border_color(theme::accent());
            let half = relative(0.5);
            match drop {
                Drop::Into { .. } => area.inset_0(),
                Drop::Beside(Side::Left) => area.top_0().bottom_0().left_0().w(half),
                Drop::Beside(Side::Right) => area.top_0().bottom_0().right_0().w(half),
                Drop::Beside(Side::Up) => area.left_0().right_0().top_0().h(half),
                Drop::Beside(Side::Down) => area.left_0().right_0().bottom_0().h(half),
            }
        });
        div()
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .track_focus(&self.focus_handle)
            .key_context("Pane")
            .child(self.render_strip(cx))
            .child(
                div()
                    .id("body")
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .on_drag_move(cx.listener(|this, event, _, cx| this.drag_over(event, cx)))
                    .on_drop(cx.listener(|this, tabs: &DraggedTabs, _, cx| {
                        this.dropped(tabs, this.drop, cx)
                    }))
                    .children(
                        self.active_item()
                            .map(|item| item.view().cached(crate::components::kept())),
                    )
                    .children(highlight),
            )
    }
}
