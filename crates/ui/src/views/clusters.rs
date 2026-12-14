use std::collections::HashMap;

use gpui::{
    App, Context, Entity, FocusHandle, Focusable, IntoElement, ParentElement, Render, ScrollHandle,
    SharedString, Styled, Window, div, prelude::*, px,
};
use services_api::{Connection, ContextId, Tone};

use super::filter_bar::Filter;
use crate::{
    assets::IconName,
    components::{Icon, ScrollbarState, connection_dot, dot, empty, scrollbar},
    shell,
    stores::{
        AppState,
        resources::{ListKey, ResourceList},
    },
    theme,
    workspace::pane::Item,
};

/// One card for each selected cluster.
pub struct Clusters {
    workloads: Entity<ResourceList>,
    nodes: Entity<ResourceList>,
    focus_handle: FocusHandle,
    scroll: ScrollHandle,
    scrollbar: ScrollbarState,
}

pub const KEY: &str = "clusters";

#[derive(Default)]
struct Summary {
    nodes: usize,
    nodes_unready: usize,
    pods: u32,
    healthy: usize,
    updating: usize,
    failing: usize,
}

impl Clusters {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let state = AppState::get(cx).clone();
        let (workloads, nodes) = state.resources.update(cx, |resources, cx| {
            let nodes = ListKey::kind("", "nodes");
            (
                resources.list(&ListKey::Workloads, cx),
                resources.list(&nodes, cx),
            )
        });
        cx.observe(&workloads, |_, _, cx| cx.notify()).detach();
        cx.observe(&nodes, |_, _, cx| cx.notify()).detach();
        cx.observe(&state.contexts, |_, _, cx| cx.notify()).detach();
        Self {
            workloads,
            nodes,
            focus_handle: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            scrollbar: ScrollbarState::default(),
        }
    }

    fn summaries(&self, cx: &App) -> HashMap<ContextId, Summary> {
        let mut summaries: HashMap<ContextId, Summary> = HashMap::new();
        for entry in self.workloads.read(cx).entries() {
            let summary = summaries
                .entry(entry.row.object.context.clone())
                .or_default();
            match entry.row.status.tone {
                Tone::Error => summary.failing += 1,
                Tone::Warning => summary.updating += 1,
                _ => summary.healthy += 1,
            }
            summary.pods += entry.row.pods.map_or(0, |pods| pods.0);
        }
        for entry in self.nodes.read(cx).entries() {
            let summary = summaries
                .entry(entry.row.object.context.clone())
                .or_default();
            summary.nodes += 1;
            if entry.row.status.tone == Tone::Error {
                summary.nodes_unready += 1;
            }
        }
        summaries
    }
}

impl Focusable for Clusters {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Item for Clusters {
    fn is_list(&self) -> bool {
        true
    }

    fn title(&self, _: &App) -> SharedString {
        "Overview".into()
    }

    fn key(&self, _: &App) -> String {
        KEY.into()
    }
}

impl Render for Clusters {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let contexts = AppState::get(cx).contexts.read(cx);
        let summaries = self.summaries(cx);
        let cards: Vec<_> = contexts
            .selected(cx)
            .into_iter()
            .map(|id| {
                let connection = contexts.connection(&id);
                let label = contexts.label(&id, cx);
                let summary = summaries.get(&id);
                let note = match &connection {
                    Connection::Connected { version, .. } => version.clone(),
                    Connection::Connecting => "Connecting…".into(),
                    Connection::Error(message) => message.clone(),
                    Connection::Disconnected => "Disconnected".into(),
                };
                let count =
                    |id: &'static str, count: usize, text: &str, tone: Tone, label: &str| {
                        let filters = vec![Filter::new("Cluster", label)];
                        (count > 0).then(|| {
                            div()
                                .id(id)
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .cursor_pointer()
                                .text_color(theme::tone(tone))
                                .hover(|this| this.underline())
                                .child(dot(theme::tone(tone)))
                                .child(format!("{count} {text}"))
                                .on_click(move |_, window, cx| {
                                    shell::open_list(
                                        ListKey::Workloads,
                                        Some(filters.clone()),
                                        window,
                                        cx,
                                    )
                                })
                        })
                    };
                let fact = |label: &str, value: String| {
                    div()
                        .flex()
                        .justify_between()
                        .text_size(px(12.))
                        .text_color(theme::muted())
                        .child(label.to_string())
                        .child(
                            div()
                                .font_family(theme::MONO)
                                .text_color(theme::text())
                                .child(value),
                        )
                };
                div()
                    .id(SharedString::from(id.to_string()))
                    .w(px(330.))
                    .p_3p5()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .bg(theme::panel())
                    .border_1()
                    .border_color(theme::border())
                    .rounded_lg()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(connection_dot(&connection))
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(14.))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child(label.clone()),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(theme::muted())
                            .child(note),
                    )
                    .children(summary.map(|summary| {
                        let nodes = match summary.nodes_unready {
                            0 => summary.nodes.to_string(),
                            unready => format!("{} ({unready} not ready)", summary.nodes),
                        };
                        div()
                            .pt_1()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(fact("Nodes", nodes))
                            .child(fact("Workload pods ready", summary.pods.to_string()))
                            .child(
                                div()
                                    .flex()
                                    .gap_3()
                                    .mt_2()
                                    .pt_2()
                                    .border_t_1()
                                    .border_color(theme::border())
                                    .text_size(px(12.))
                                    .children(count(
                                        "healthy",
                                        summary.healthy,
                                        "healthy",
                                        Tone::Good,
                                        &label,
                                    ))
                                    .children(count(
                                        "updating",
                                        summary.updating,
                                        "updating",
                                        Tone::Warning,
                                        &label,
                                    ))
                                    .children(count(
                                        "failing",
                                        summary.failing,
                                        "failing",
                                        Tone::Error,
                                        &label,
                                    )),
                            )
                    }))
            })
            .collect();
        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .track_focus(&self.focus_handle)
            .child(
                div()
                    .flex_none()
                    .px_4()
                    .pt_3()
                    .pb_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Icon::new(IconName::Cluster)
                            .size(18.)
                            .color(theme::folder()),
                    )
                    .child(
                        div()
                            .text_size(px(18.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child("Overview"),
                    ),
            )
            .child(if cards.is_empty() {
                empty("Select a context on the left to connect to it.").into_any_element()
            } else {
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .id("cards")
                            .size_full()
                            .overflow_y_scroll()
                            .restrict_scroll_to_axis()
                            .track_scroll(&self.scroll)
                            .p_4()
                            .flex()
                            .flex_wrap()
                            .items_start()
                            .content_start()
                            .gap_3()
                            .children(cards),
                    )
                    .child(scrollbar(
                        &self.scroll,
                        &self.scrollbar,
                        gpui::Axis::Vertical,
                    ))
                    .into_any_element()
            })
    }
}
