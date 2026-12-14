//! The area beside the sidebar: panes of tabs, divided however the user drags them.

pub mod pane;
pub mod tree;

use std::rc::Rc;

use gpui::{
    AnyElement, App, Axis, Context, DragMoveEvent, Entity, EntityId, FocusHandle, Focusable,
    IntoElement, ParentElement, Render, Styled, Window, actions, div, prelude::*, px, relative,
};

use crate::{components::NoPreview, theme};
use pane::{BoxedItem, Drop, Item, Pane, PaneEvent};
use tree::{Side, Tree};

actions!(
    workspace,
    [CloseTab, NextTab, PreviousTab, SplitRight, SplitDown]
);

pub struct Workspace {
    tree: Tree<Entity<Pane>>,
    active: Entity<Pane>,
    /// Every pane that has been active, the latest last.
    recent: Vec<Entity<Pane>>,
    focus_handle: FocusHandle,
}

/// Carried while a divider between panes is dragged.
#[derive(Clone)]
struct DividerDrag {
    path: Vec<usize>,
    index: usize,
}

impl Focusable for Workspace {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Workspace {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let pane = Self::new_pane(window, cx);
        let mut workspace = Self {
            tree: Tree::Leaf(pane.clone()),
            active: pane,
            recent: Vec::new(),
            focus_handle: cx.focus_handle(),
        };
        workspace.tree_changed(cx);
        workspace
    }

    fn new_pane(window: &mut Window, cx: &mut Context<Self>) -> Entity<Pane> {
        let pane = cx.new(|cx| Pane::new(window, cx));
        cx.subscribe_in(&pane, window, Self::pane_event).detach();
        // Which tab is in front matters to the sidebar, which only watches the workspace.
        cx.observe(&pane, |_, _, cx| cx.notify()).detach();
        pane
    }

    pub fn panes(&self) -> Vec<Entity<Pane>> {
        self.tree.leaves()
    }

    pub fn active_pane(&self) -> &Entity<Pane> {
        &self.active
    }

    pub fn active_item(&self, cx: &App) -> Option<BoxedItem> {
        self.active.read(cx).active_item().cloned()
    }

    fn find(
        &self,
        matches: impl Fn(&BoxedItem) -> bool,
        cx: &App,
    ) -> Option<(Entity<Pane>, usize)> {
        self.panes().into_iter().find_map(|pane| {
            let index = pane.read(cx).items().position(&matches)?;
            Some((pane, index))
        })
    }

    /// Goes to the tab with this key, or opens one made by `build`.
    pub fn open<T: Item>(
        &mut self,
        key: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
        build: impl FnOnce(&mut Window, &mut App) -> Entity<T>,
    ) {
        if !self.go_to(key, window, cx) {
            let item = build(window, cx);
            let pane = self.active.clone();
            pane.update(cx, |pane, cx| {
                pane.add(Rc::new(item), None, cx);
                pane.focus_active(window, cx);
            });
        }
    }

    /// Opens something picked from a list without covering the list: in the pane without a list
    /// that was used last, or else in a new one beside it.
    pub fn open_beside<T: Item>(
        &mut self,
        list: EntityId,
        key: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
        build: impl FnOnce(&mut Window, &mut App) -> Entity<T>,
    ) {
        let Some((from, _)) = self.find(|item| item.id() == list, cx) else {
            return self.open(key, window, cx, build);
        };
        let existing = self.find(|item| item.key(cx) == key, cx);
        if existing.as_ref().is_some_and(|(pane, _)| *pane != from) {
            self.go_to(key, window, cx);
            return;
        }
        let shows_list = |pane: &Entity<Pane>| {
            let pane = pane.read(cx);
            pane.active_item().is_some_and(|item| item.is_list(cx))
        };
        let target = self
            .recent
            .iter()
            .rev()
            .find(|pane| **pane != from && !shows_list(pane))
            .cloned();
        let target = target.unwrap_or_else(|| {
            let new = Self::new_pane(window, cx);
            self.tree.split(&from, new.clone(), Side::Right);
            new
        });
        if let Some((_, index)) = existing {
            // It is behind the list. Moving it keeps whatever was being done in it.
            let id = from.read(cx).items().nth(index).map(|item| item.id());
            self.move_items(&from, id.into_iter().collect(), &target, None, window, cx);
        } else {
            let item = build(window, cx);
            self.active = target.clone();
            self.tree_changed(cx);
            target.update(cx, |pane, cx| {
                pane.add(Rc::new(item), None, cx);
                pane.focus_active(window, cx);
            });
        }
    }

    pub fn go_to(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some((pane, index)) = self.find(|item| item.key(cx) == key, cx) else {
            return false;
        };
        self.set_active(&pane, cx);
        pane.update(cx, |pane, cx| pane.activate(index, window, cx));
        true
    }

    /// Shows an item in place of an existing tab, wherever that tab is.
    pub fn replace(
        &mut self,
        id: EntityId,
        item: BoxedItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some((pane, _)) = self.find(|item| item.id() == id, cx) else {
            return false;
        };
        self.set_active(&pane, cx);
        pane.update(cx, |pane, cx| {
            pane.replace(id, item, cx);
            pane.focus_active(window, cx);
        });
        true
    }

    fn set_active(&mut self, pane: &Entity<Pane>, cx: &mut Context<Self>) {
        if self.active != *pane {
            self.active = pane.clone();
            self.tree_changed(cx);
        }
    }

    fn tree_changed(&mut self, cx: &mut Context<Self>) {
        let panes = self.panes();
        let only = panes.len() == 1;
        self.recent
            .retain(|pane| *pane != self.active && panes.contains(pane));
        self.recent.push(self.active.clone());
        for pane in panes {
            let active = pane == self.active;
            pane.update(cx, |pane, cx| {
                if pane.is_active != active || pane.is_only != only {
                    pane.is_active = active;
                    pane.is_only = only;
                    cx.notify();
                }
            });
        }
        cx.notify();
    }

    fn pane_event(
        &mut self,
        pane: &Entity<Pane>,
        event: &PaneEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            PaneEvent::Focused => self.set_active(pane, cx),
            PaneEvent::Empty => self.remove(pane, window, cx),
            PaneEvent::Split(side) => self.split(pane, *side, window, cx),
            PaneEvent::Join => self.join(pane, window, cx),
            PaneEvent::Dropped { tabs, at } => {
                let items: Vec<_> = match tabs.item {
                    Some(id) => vec![id],
                    None => tabs.from.read(cx).items().map(|item| item.id()).collect(),
                };
                // A pane's only tab dropped on its own edge would end up where it started.
                let whole = items.len() == tabs.from.read(cx).len();
                if whole && tabs.from == *pane && matches!(at, Drop::Beside(_)) {
                    return;
                }
                let target = match at {
                    Drop::Into { .. } => pane.clone(),
                    Drop::Beside(side) => {
                        let new = Self::new_pane(window, cx);
                        self.tree.split(pane, new.clone(), *side);
                        new
                    }
                };
                let index = match at {
                    Drop::Into { index } => *index,
                    Drop::Beside(_) => None,
                };
                self.move_items(&tabs.from, items, &target, index, window, cx);
            }
        }
    }

    fn move_items(
        &mut self,
        from: &Entity<Pane>,
        ids: Vec<EntityId>,
        to: &Entity<Pane>,
        index: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if from == to && ids.len() > 1 {
            return;
        }
        let mut index = index;
        for id in ids {
            if from == to
                && let (Some(at), Some(current)) = (&mut index, from.read(cx).index_of(id))
                && current < *at
            {
                // Taking it out shifts everything after it.
                *at -= 1;
            }
            if let Some(item) = from.update(cx, |pane, cx| pane.take(id, cx)) {
                to.update(cx, |pane, cx| pane.add(item, index, cx));
                index = index.map(|index| index + 1);
            }
        }
        self.set_active(to, cx);
        if from != to && from.read(cx).is_empty() {
            self.tree.remove(from);
        }
        self.tree_changed(cx);
        to.update(cx, |pane, cx| pane.focus_active(window, cx));
    }

    fn split(
        &mut self,
        pane: &Entity<Pane>,
        side: Side,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(item) = pane.read(cx).active_item().map(|item| item.id()) else {
            return;
        };
        if pane.read(cx).len() < 2 {
            return;
        }
        let new = Self::new_pane(window, cx);
        self.tree.split(pane, new.clone(), side);
        self.move_items(pane, vec![item], &new, None, window, cx);
    }

    fn join(&mut self, pane: &Entity<Pane>, window: &mut Window, cx: &mut Context<Self>) {
        let panes = self.panes();
        let Some(index) = panes.iter().position(|candidate| candidate == pane) else {
            return;
        };
        let neighbour = panes
            .get(index + 1)
            .or_else(|| panes.get(index.wrapping_sub(1)));
        if let Some(neighbour) = neighbour.cloned() {
            let items = pane.read(cx).items().map(|item| item.id()).collect();
            let end = neighbour.read(cx).len();
            self.move_items(pane, items, &neighbour, Some(end), window, cx);
        }
    }

    fn remove(&mut self, pane: &Entity<Pane>, window: &mut Window, cx: &mut Context<Self>) {
        if self.tree.remove(pane) {
            if self.active == *pane
                && let Some(next) = self.panes().first().cloned()
            {
                next.update(cx, |pane, cx| pane.focus_active(window, cx));
                self.active = next;
            }
            self.tree_changed(cx);
        }
    }

    fn render_tree(
        &self,
        tree: &Tree<Entity<Pane>>,
        path: Vec<usize>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (axis, children, shares) = match tree {
            Tree::Leaf(pane) => return pane.clone().into_any_element(),
            Tree::Split {
                axis,
                children,
                shares,
            } => (*axis, children, shares),
        };
        let horizontal = axis == Axis::Horizontal;
        let mut container = div()
            .id(gpui::ElementId::Name(format!("split-{path:?}").into()))
            .size_full()
            .flex()
            .when(!horizontal, |this| this.flex_col())
            .on_drag_move(cx.listener({
                let path = path.clone();
                move |this, event: &DragMoveEvent<DividerDrag>, _, cx| {
                    let drag = event.drag(cx).clone();
                    if drag.path == path {
                        let offset = event.event.position - event.bounds.origin;
                        let position = if horizontal {
                            offset.x / event.bounds.size.width
                        } else {
                            offset.y / event.bounds.size.height
                        };
                        this.tree.move_divider(&path, drag.index, position);
                        cx.notify();
                    }
                }
            }));
        for (index, (child, share)) in children.iter().zip(shares).enumerate() {
            let mut child_path = path.clone();
            child_path.push(index);
            if index > 0 {
                let drag = DividerDrag {
                    path: path.clone(),
                    index: index - 1,
                };
                let reset = path.clone();
                let grab = div()
                    .id(("divider", index))
                    .absolute()
                    .occlude()
                    .when_else(
                        horizontal,
                        |this| {
                            this.top_0()
                                .bottom_0()
                                .left(px(-4.))
                                .w(px(9.))
                                .cursor_col_resize()
                        },
                        |this| {
                            this.left_0()
                                .right_0()
                                .top(px(-4.))
                                .h(px(9.))
                                .cursor_row_resize()
                        },
                    )
                    .on_drag(drag, |_, _, _, cx| cx.new(|_| NoPreview))
                    .on_click(cx.listener(move |this, event: &gpui::ClickEvent, _, cx| {
                        if event.click_count() == 2 {
                            this.tree.even_out(&reset);
                            cx.notify();
                        }
                    }));
                let line = div()
                    .relative()
                    .flex_none()
                    .bg(theme::border())
                    .when_else(
                        horizontal,
                        |this| this.w(px(1.)).h_full(),
                        |this| this.h(px(1.)).w_full(),
                    )
                    // Painted after both neighbours, which would otherwise take its clicks.
                    .child(gpui::deferred(grab));
                container = container.child(line);
            }
            let child = self.render_tree(child, child_path, cx);
            let mut slot = div()
                .min_w_0()
                .min_h_0()
                .overflow_hidden()
                .flex_basis(relative(0.));
            slot.style().flex_grow = Some(*share);
            slot.style().flex_shrink = Some(1.);
            container = container.child(if horizontal {
                slot.h_full().child(child)
            } else {
                slot.w_full().child(child)
            });
        }
        container.into_any_element()
    }
}

impl Render for Workspace {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tree = self.render_tree(&self.tree, Vec::new(), cx);
        div()
            .size_full()
            .key_context("Workspace")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &CloseTab, window, cx| {
                this.active
                    .clone()
                    .update(cx, |pane, cx| pane.close_active(window, cx))
            }))
            .on_action(cx.listener(|this, _: &NextTab, window, cx| {
                this.active
                    .clone()
                    .update(cx, |pane, cx| pane.step(true, window, cx))
            }))
            .on_action(cx.listener(|this, _: &PreviousTab, window, cx| {
                this.active
                    .clone()
                    .update(cx, |pane, cx| pane.step(false, window, cx))
            }))
            .on_action(cx.listener(|this, _: &SplitRight, window, cx| {
                this.split(&this.active.clone(), Side::Right, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SplitDown, window, cx| {
                this.split(&this.active.clone(), Side::Down, window, cx)
            }))
            .child(tree)
    }
}

pub(crate) fn bind_keys(cx: &mut App) {
    editor::bind(
        cx,
        None,
        vec![
            ("secondary-w", Box::new(CloseTab)),
            ("ctrl-tab", Box::new(NextTab)),
            ("ctrl-shift-tab", Box::new(PreviousTab)),
            ("secondary-\\", Box::new(SplitRight)),
            ("secondary-shift-\\", Box::new(SplitDown)),
        ],
    );
}
