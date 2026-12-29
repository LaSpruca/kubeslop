//! The whole interface against the made-up clusters, driven the way a person would.

use std::{
    rc::Rc,
    sync::{Arc, Mutex},
    time::Duration,
};

use editor::Editor;
use futures::future::BoxFuture;
use gpui::{
    Bounds, Entity, EntityInputHandler as _, Modifiers, MouseButton, Pixels, Point, ScrollDelta,
    ScrollEvent, TestAppContext, TouchPhase, VisualTestContext, point, px, size,
};
use services_api::{
    ContextId, ErrorKind, EventStream, KindId, ObjectRef, Request, Response, ServiceError,
    Services, ServicesHandle, Topic,
};

use crate::{
    demo::DemoServices,
    nav::Destination,
    shell::{self, Shell},
    stores::{AppState, resources::ListKey, settings::Host},
    views::{
        create_view::{CreateView, Mode},
        filter_bar::Filters,
        object_view::{ObjectView, show_tab},
        port_forward::ForwardDialog,
        resource_table::ResourceTable,
        usage_charts::{Metric, UsageCharts, amount_text},
    },
    workspace::{SplitDown, pane::Pane},
};

struct TestHost;

impl Host for TestHost {
    fn load_settings(&self) -> Option<String> {
        Some(r#"{"contexts":[{"id":"gke-staging","connect_at_startup":true}]}"#.into())
    }

    fn save_settings(&self, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

fn start(cx: &mut TestAppContext) -> (Entity<Shell>, ServicesHandle, &mut VisualTestContext) {
    let services: ServicesHandle = Arc::new(DemoServices::new(cx.executor(), false));
    cx.update(|cx| shell::init(services.clone(), Rc::new(TestHost), cx));
    let (shell, cx) = cx.add_window_view(Shell::new);
    settle(cx);
    (shell, services, cx)
}

/// The demo backend takes a moment to answer, as a real one would.
fn settle(cx: &mut VisualTestContext) {
    for _ in 0..30 {
        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
    }
}

fn checkout() -> ObjectRef {
    ObjectRef {
        context: ContextId::from("gke-staging"),
        kind: KindId::new("apps", "v1", "deployments"),
        kind_name: "Deployment".into(),
        namespace: "shop".into(),
        name: "checkout".into(),
    }
}

fn open(object: ObjectRef, tab: &str, cx: &mut VisualTestContext) -> Entity<ObjectView> {
    let view = cx
        .update(|window, cx| shell::open_object(object, window, cx))
        .unwrap();
    settle(cx);
    cx.update(|window, cx| show_tab(&view, tab, window, cx));
    settle(cx);
    view
}

async fn detail(services: &ServicesHandle) -> services_api::ObjectDetail {
    match services
        .request(Request::GetObject { object: checkout() })
        .await
    {
        Ok(Response::Object(detail)) => *detail,
        other => panic!("unexpected answer: {other:?}"),
    }
}

fn select(editor: &Entity<Editor>, text: &str, cx: &mut VisualTestContext) {
    editor.update(cx, |editor, cx| {
        let start = editor.text().find(text).unwrap();
        editor.go_to(start..start + text.len(), cx);
    });
}

#[gpui::test]
fn browsing_reuses_the_list_tab(cx: &mut TestAppContext) {
    let (_, _, cx) = start(cx);
    let titles = |cx: &mut VisualTestContext| {
        cx.update(|_, cx| {
            let workspace = shell::workspace(cx);
            let panes = workspace.read(cx).panes().to_vec();
            let items = panes
                .iter()
                .flat_map(|pane| pane.read(cx).items().cloned().collect::<Vec<_>>());
            items
                .map(|item| item.title(cx).to_string())
                .collect::<Vec<_>>()
        })
    };
    assert_eq!(titles(cx), ["All workloads"]);
    let pods = Destination::List(ListKey::kind("", "pods"));
    cx.update(|window, cx| shell::navigate(pods.clone(), false, window, cx));
    assert_eq!(titles(cx), ["Pods"]);
    cx.update(|window, cx| shell::navigate(Destination::Clusters, true, window, cx));
    assert_eq!(titles(cx), ["Pods", "Overview"]);
    cx.update(|window, cx| shell::navigate(pods, false, window, cx));
    assert_eq!(titles(cx), ["Pods", "Overview"]);
}

/// The title of the tab in front.
fn front(cx: &mut VisualTestContext) -> String {
    cx.update(|_, cx| {
        let item = shell::workspace(cx).read(cx).active_item(cx).unwrap();
        item.title(cx).to_string()
    })
}

#[gpui::test]
fn rows_open_with_the_mouse_and_the_keyboard(cx: &mut TestAppContext) {
    let (_, _, cx) = start(cx);
    let workloads = Destination::List(ListKey::Workloads);
    let row = cx
        .debug_bounds("row checkout")
        .expect("the row is on screen");
    cx.simulate_click(row.center(), Modifiers::default());
    settle(cx);
    assert_eq!(front(cx), "checkout");

    cx.update(|window, cx| shell::navigate(workloads, false, window, cx));
    settle(cx);
    assert_eq!(front(cx), "All workloads");
    // The row that was clicked is still selected.
    cx.simulate_keystrokes("enter");
    settle(cx);
    assert_eq!(front(cx), "checkout");
}

/// The demo backend, except that deleting some objects is refused.
struct Guarded {
    demo: DemoServices,
    refused: &'static [&'static str],
    deleted: Arc<Mutex<Vec<String>>>,
}

impl Services for Guarded {
    fn request(&self, request: Request) -> BoxFuture<'static, Result<Response, ServiceError>> {
        if let Request::Delete { object } = &request {
            if self.refused.contains(&&*object.name) {
                let error = ServiceError::new(ErrorKind::Forbidden, "You may not delete this");
                return Box::pin(async move { Err(error) });
            }
            self.deleted.lock().unwrap().push(object.name.to_string());
        }
        self.demo.request(request)
    }

    fn subscribe(&self, topic: Topic) -> EventStream {
        self.demo.subscribe(topic)
    }
}

fn start_guarded<'a>(
    refused: &'static [&'static str],
    cx: &'a mut TestAppContext,
) -> (Arc<Mutex<Vec<String>>>, &'a mut VisualTestContext) {
    let deleted = Arc::<Mutex<Vec<String>>>::default();
    let services = Arc::new(Guarded {
        demo: DemoServices::new(cx.executor(), false),
        refused,
        deleted: deleted.clone(),
    });
    cx.update(|cx| shell::init(services, Rc::new(TestHost), cx));
    let (_, cx) = cx.add_window_view(Shell::new);
    settle(cx);
    (deleted, cx)
}

fn click(name: &'static str, modifiers: Modifiers, cx: &mut VisualTestContext) {
    let bounds = cx.debug_bounds(name).expect("it is on screen");
    // Past the tick box, for a row.
    let across = if name.starts_with("row") { 60. } else { 13. };
    cx.simulate_click(bounds.origin + point(px(across), px(10.)), modifiers);
    settle(cx);
}

fn table(cx: &mut VisualTestContext) -> Entity<ResourceTable> {
    cx.update(|_, cx| {
        let pane = shell::workspace(cx).read(cx).panes()[0].clone();
        let item = pane.read(cx).items().next().cloned().unwrap();
        item.view().downcast::<ResourceTable>().unwrap()
    })
}

fn marked(cx: &mut VisualTestContext) -> Vec<String> {
    let table = table(cx);
    cx.update(|_, cx| table.read(cx).marked_names())
}

fn shown(cx: &mut VisualTestContext) -> Vec<String> {
    let table = table(cx);
    cx.update(|_, cx| table.read(cx).shown_names())
}

#[gpui::test]
fn several_rows_are_deleted_together(cx: &mut TestAppContext) {
    let (deleted, cx) = start_guarded(&[], cx);
    let before = cx.debug_bounds("row checkout");
    click("tick cart", Modifiers::default(), cx);
    assert_eq!(cx.debug_bounds("row checkout"), before, "rows stay put");
    click("tick checkout", Modifiers::default(), cx);
    assert_eq!(panes(cx), [["All workloads"]], "ticking doesn't open");
    assert!(cx.debug_bounds("selection").is_some());
    assert_eq!(marked(cx), ["cart", "checkout"]);

    cx.simulate_keystrokes("delete");
    settle(cx);
    assert!(deleted.lock().unwrap().is_empty(), "it asks first");
    cx.simulate_keystrokes("escape");
    settle(cx);
    assert!(deleted.lock().unwrap().is_empty());
    assert_eq!(marked(cx), ["cart", "checkout"]);

    cx.simulate_keystrokes("delete enter");
    settle(cx);
    assert_eq!(*deleted.lock().unwrap(), ["cart", "checkout"]);
    assert!(marked(cx).is_empty());
    let left = shown(cx);
    assert!(!left.is_empty() && !left.contains(&"cart".into()));
}

#[gpui::test]
fn what_could_not_be_deleted_stays_selected(cx: &mut TestAppContext) {
    let (deleted, cx) = start_guarded(&["checkout"], cx);
    click("tick cart", Modifiers::default(), cx);
    click("tick checkout", Modifiers::default(), cx);
    cx.simulate_keystrokes("delete enter");
    settle(cx);
    assert_eq!(*deleted.lock().unwrap(), ["cart"]);
    assert_eq!(marked(cx), ["checkout"]);
    let unread = cx.update(|_, cx| AppState::get(cx).notifications.read(cx).unread());
    assert_eq!(unread, 1);
}

#[gpui::test]
fn rows_are_selected_in_ranges(cx: &mut TestAppContext) {
    let (deleted, cx) = start_guarded(&[], cx);
    let all = shown(cx);
    let position = |name: &str| all.iter().position(|shown| shown == name).unwrap();
    let range = all[position("cart")..=position("checkout")].to_vec();
    assert!(range.len() >= 2);

    let secondary = cx.update(|_, cx| Modifiers::secondary_key(cx));
    click("row cart", secondary, cx);
    assert_eq!(marked(cx), ["cart"]);
    let shift = Modifiers {
        shift: true,
        ..Modifiers::default()
    };
    click("row checkout", shift, cx);
    assert_eq!(marked(cx), range);

    cx.simulate_keystrokes("escape");
    assert!(marked(cx).is_empty());
    click("tick all", Modifiers::default(), cx);
    assert_eq!(marked(cx), all);
    click("tick all", Modifiers::default(), cx);
    assert!(marked(cx).is_empty());

    // From the row clicked last, down two and back up one.
    cx.simulate_keystrokes("k k k k k k k k k k k k k k k k k k k k k k k k");
    cx.simulate_keystrokes("shift-down shift-down");
    assert_eq!(marked(cx), all[..3]);
    cx.simulate_keystrokes("shift-up");
    assert_eq!(marked(cx), all[..2]);
    cx.simulate_keystrokes("space");
    assert_eq!(marked(cx), all[..1]);
    assert_eq!(panes(cx), [["All workloads"]]);
    assert!(deleted.lock().unwrap().is_empty());
}

#[gpui::test]
fn rows_out_of_sight_are_not_deleted(cx: &mut TestAppContext) {
    let (deleted, cx) = start_guarded(&[], cx);
    click("tick cart", Modifiers::default(), cx);
    click("tick checkout", Modifiers::default(), cx);
    let table = table(cx);
    cx.update(|_, cx| {
        table.update(cx, |table, cx| {
            let mut filters = table.filters(cx);
            filters.text = "checkout".into();
            table.set_filters(filters, cx);
        })
    });
    settle(cx);
    assert_eq!(marked(cx), ["checkout"]);
    cx.simulate_keystrokes("delete enter");
    settle(cx);
    assert_eq!(*deleted.lock().unwrap(), ["checkout"]);
}

/// The titles of the tabs in each pane.
fn panes(cx: &mut VisualTestContext) -> Vec<Vec<String>> {
    cx.update(|_, cx| {
        let panes = shell::workspace(cx).read(cx).panes();
        let titles = |pane: &Entity<Pane>| {
            let items = pane.read(cx).items();
            items.map(|item| item.title(cx).to_string()).collect()
        };
        panes.iter().map(titles).collect()
    })
}

fn click_row(name: &'static str, cx: &mut VisualTestContext) {
    let row = cx.debug_bounds(name).expect("the row is on screen");
    cx.simulate_click(row.origin + point(px(40.), px(10.)), Modifiers::default());
    settle(cx);
}

#[gpui::test]
fn objects_open_beside_the_list(cx: &mut TestAppContext) {
    let (_, _, cx) = start(cx);
    click_row("row checkout", cx);
    assert_eq!(panes(cx), [vec!["All workloads"], vec!["checkout"]]);

    click_row("row cart", cx);
    assert_eq!(panes(cx), [vec!["All workloads"], vec!["checkout", "cart"]]);
    assert_eq!(front(cx), "cart");

    // Going back to one that is open doesn't open it twice.
    click_row("row checkout", cx);
    assert_eq!(panes(cx), [vec!["All workloads"], vec!["checkout", "cart"]]);
    assert_eq!(front(cx), "checkout");

    // With several to choose from, the one used last gets it.
    cx.dispatch_action(SplitDown);
    settle(cx);
    let split = [vec!["All workloads"], vec!["cart"], vec!["checkout"]];
    assert_eq!(panes(cx), split);
    click_row("row cart", cx);
    click_row("row storefront", cx);
    assert_eq!(panes(cx)[1], ["cart", "storefront"]);
}

#[gpui::test]
fn an_object_behind_its_list_moves_beside_it(cx: &mut TestAppContext) {
    let (_, _, cx) = start(cx);
    open(checkout(), "YAML", cx);
    assert_eq!(panes(cx), [["All workloads", "checkout"]]);
    let list = Destination::List(ListKey::Workloads);
    cx.update(|window, cx| shell::navigate(list, false, window, cx));
    settle(cx);
    click_row("row checkout", cx);
    assert_eq!(panes(cx), [["All workloads"], ["checkout"]]);
}

/// Presses on `from`, moves the mouse there in steps, as a hand would, and lets go.
fn drag(from: Point<Pixels>, to: Point<Pixels>, cx: &mut VisualTestContext) {
    cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::default());
    for step in 1..=8 {
        let position = from + (to - from) * (step as f32 / 8.);
        cx.simulate_mouse_move(position, MouseButton::Left, Modifiers::default());
    }
    cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::default());
    settle(cx);
}

fn tab(title: &'static str, cx: &mut VisualTestContext) -> Bounds<Pixels> {
    let selector: &'static str = Box::leak(format!("tab {title}").into_boxed_str());
    cx.debug_bounds(selector).expect("the tab is on screen")
}

/// Three objects open beside the list, in the order they were opened.
fn three_tabs(cx: &mut VisualTestContext) {
    cx.simulate_resize(size(px(2000.), px(800.)));
    settle(cx);
    for row in ["row checkout", "row cart", "row storefront"] {
        click_row(row, cx);
    }
    assert_eq!(panes(cx)[1], ["checkout", "cart", "storefront"]);
}

#[gpui::test]
fn tabs_move_to_where_they_are_dropped(cx: &mut TestAppContext) {
    let (_, _, cx) = start(cx);
    three_tabs(cx);
    // To the right: it takes the place of the tab it is dropped on.
    drag(tab("checkout", cx).center(), tab("cart", cx).center(), cx);
    assert_eq!(panes(cx)[1], ["cart", "checkout", "storefront"]);
    // To the left.
    drag(tab("storefront", cx).center(), tab("cart", cx).center(), cx);
    assert_eq!(panes(cx)[1], ["storefront", "cart", "checkout"]);
    // To the end, past the last tab.
    let end = tab("checkout", cx).top_right() + point(px(40.), px(10.));
    drag(tab("storefront", cx).center(), end, cx);
    assert_eq!(panes(cx)[1], ["cart", "checkout", "storefront"]);
    // Held near its left edge, then dropped on its neighbour.
    let held = tab("checkout", cx).origin + point(px(12.), px(15.));
    drag(held, tab("cart", cx).center(), cx);
    assert_eq!(panes(cx)[1], ["checkout", "cart", "storefront"]);
    // Onto itself: nothing changes.
    drag(
        tab("cart", cx).center(),
        tab("cart", cx).center() + point(px(9.), px(0.)),
        cx,
    );
    assert_eq!(panes(cx)[1], ["checkout", "cart", "storefront"]);
}

#[gpui::test]
fn a_tab_dropped_on_its_own_pane_stays_put(cx: &mut TestAppContext) {
    let (_, _, cx) = start(cx);
    three_tabs(cx);
    let middle = tab("cart", cx).center() + point(px(0.), px(300.));
    drag(tab("checkout", cx).center(), middle, cx);
    assert_eq!(panes(cx)[1], ["checkout", "cart", "storefront"]);
}

#[gpui::test]
fn tabs_move_between_panes(cx: &mut TestAppContext) {
    let (_, _, cx) = start(cx);
    three_tabs(cx);
    // The list's pane runs from its tab to the first tab of the pane beside it.
    let middle = (tab("All workloads", cx).origin.x + tab("checkout", cx).origin.x) / 2.;
    // Into the middle of another pane.
    drag(tab("cart", cx).center(), point(middle, px(400.)), cx);
    assert_eq!(
        panes(cx),
        [
            vec!["All workloads", "cart"],
            vec!["checkout", "storefront"]
        ]
    );
    // Onto the bottom edge of another pane: a new pane under it.
    drag(tab("checkout", cx).center(), point(middle, px(720.)), cx);
    assert_eq!(
        panes(cx),
        [
            vec!["All workloads", "cart"],
            vec!["checkout"],
            vec!["storefront"]
        ]
    );
    // The last tab of a pane, onto another pane's tab strip: its pane goes.
    drag(tab("checkout", cx).center(), tab("cart", cx).center(), cx);
    assert_eq!(
        panes(cx),
        [
            vec!["All workloads", "checkout", "cart"],
            vec!["storefront"]
        ]
    );
}

#[gpui::test]
fn typing_more_of_a_log_filter_narrows_it(cx: &mut TestAppContext) {
    let (_, _, cx) = start(cx);
    let view = open(checkout(), "Logs", cx);
    let logs = view.read_with(cx, |view, _| view.logs().unwrap());
    let shown = |cx: &mut VisualTestContext| {
        logs.read_with(cx, |logs, _| {
            (0..)
                .map_while(|index| logs.shown(index).map(str::to_string))
                .collect::<Vec<_>>()
        })
    };
    let filter = |text: &str, cx: &mut VisualTestContext| {
        logs.update(cx, |logs, _| logs.filter_lines(text));
        shown(cx)
    };
    let all = shown(cx);
    let having = |text: &str| -> Vec<String> {
        all.iter()
            .filter(|line| line.to_lowercase().contains(text))
            .cloned()
            .collect()
    };
    assert!(!all.is_empty());

    let wide = filter("Or", cx);
    assert_eq!(wide, having("or"));
    assert!(wide.len() < all.len(), "the filter hides something");
    let narrow = filter("Ord", cx);
    assert_eq!(narrow, having("ord"));
    assert!(narrow.len() < wide.len(), "typing more hides more");
    assert_eq!(filter("Or", cx), wide, "deleting brings lines back");
    assert_eq!(filter("", cx), all);
}

#[gpui::test]
fn log_text_can_be_selected_and_copied(cx: &mut TestAppContext) {
    let (_, _, cx) = start(cx);
    cx.simulate_resize(size(px(1600.), px(900.)));
    let view = open(checkout(), "Logs", cx);
    let logs = view.read_with(cx, |view, _| view.logs().unwrap());
    let shown = |index, cx: &mut VisualTestContext| {
        logs.read_with(cx, |logs, _| logs.shown(index).unwrap().to_string())
    };
    let text = |index: usize, cx: &mut VisualTestContext| {
        let selector: &'static str = Box::leak(format!("log text {index}").into_boxed_str());
        cx.debug_bounds(selector).expect("the line is on screen")
    };
    let copied = |cx: &mut VisualTestContext| {
        cx.simulate_keystrokes("secondary-c");
        cx.read_from_clipboard()
            .and_then(|item| item.text())
            .unwrap_or_default()
    };
    // The view follows the end, so the first lines on screen are some way down.
    let first = (0..1000)
        .find(|index| {
            let selector: &'static str = Box::leak(format!("log text {index}").into_boxed_str());
            cx.debug_bounds(selector).is_some()
        })
        .expect("some lines are on screen");
    // The first can be half hidden under the toolbar.
    let first = first + 3;

    // Dragged from the start of one line to past the end of the next.
    let from = text(first, cx).origin + point(px(1.), px(9.));
    let to = text(first + 1, cx).top_right() + point(px(80.), px(9.));
    drag(from, to, cx);
    let expected = format!("{}\n{}", shown(first, cx), shown(first + 1, cx));
    assert_eq!(copied(cx), expected);

    // A double click takes a word.
    let word = text(first, cx).origin + point(px(2.), px(9.));
    cx.simulate_event(gpui::MouseDownEvent {
        position: word,
        button: MouseButton::Left,
        modifiers: Modifiers::default(),
        click_count: 2,
        first_mouse: false,
    });
    cx.simulate_mouse_up(word, MouseButton::Left, Modifiers::default());
    let word_shown = shown(first, cx);
    // As in key=value logs: the key alone.
    let word_shown = word_shown.split([' ', '=']).next().unwrap_or_default();
    assert_eq!(copied(cx), word_shown);

    // Colour codes are drawn, not copied.
    let coloured = shown(5, cx);
    assert_eq!(coloured, "INFO cache warmed in 42ms");
    cx.simulate_keystrokes("secondary-a");
    assert!(copied(cx).contains("\nINFO cache warmed in 42ms\n"));
}

#[gpui::test]
fn a_gesture_scrolls_one_way(cx: &mut TestAppContext) {
    let (_, _, cx) = start(cx);
    cx.simulate_resize(size(px(700.), px(300.)));
    settle(cx);
    let table = cx.update(|_, cx| {
        let item = shell::workspace(cx).read(cx).active_item(cx).unwrap();
        item.view().downcast::<ResourceTable>().unwrap()
    });
    let scroll = |x: f32, y: f32, touch_phase, cx: &mut VisualTestContext| {
        cx.simulate_event(ScrollEvent {
            position: point(px(500.), px(200.)),
            delta: ScrollDelta::Pixels(point(px(x), px(y))),
            touch_phase,
            ..Default::default()
        });
        settle(cx);
        table.read_with(cx, |table, _| table.scroll_position())
    };
    let start = scroll(0., 0., TouchPhase::Started, cx);
    scroll(-3., -20., TouchPhase::Started, cx);
    let down = scroll(-3., -20., TouchPhase::Moved, cx);
    assert_eq!(down.x, start.x);
    assert_eq!(down.y, start.y - px(40.));
    scroll(0., 0., TouchPhase::Ended, cx);
    let across = scroll(-20., -3., TouchPhase::Started, cx);
    assert_eq!(across.x, down.x - px(20.));
    assert_eq!(across.y, down.y);
}

#[gpui::test]
async fn an_edit_is_reviewed_before_it_is_applied(cx: &mut TestAppContext) {
    let (_, services, cx) = start(cx);
    let view = open(checkout(), "YAML", cx);
    let yaml = view.read_with(cx, |view, _| view.yaml().unwrap());
    let editor = yaml.read_with(cx, |yaml, _| yaml.editor().clone());

    select(&editor, "replicas: 6", cx);
    cx.simulate_input("replicas: 4");
    cx.simulate_keystrokes("secondary-s");
    settle(cx);
    assert!(yaml.read_with(cx, |yaml, _| yaml.is_reviewing()));
    assert_eq!(
        detail(&services).await.replicas,
        Some(6),
        "reviewing must change nothing"
    );

    yaml.update(cx, |yaml, cx| yaml.apply(cx));
    settle(cx);
    assert_eq!(detail(&services).await.replicas, Some(4));
    assert!(!yaml.read_with(cx, |yaml, cx| yaml.has_unsaved_changes(cx)));
}

#[gpui::test]
async fn somebody_elses_change_is_not_overwritten(cx: &mut TestAppContext) {
    let (_, services, cx) = start(cx);
    let view = open(checkout(), "YAML", cx);
    let yaml = view.read_with(cx, |view, _| view.yaml().unwrap());
    let editor = yaml.read_with(cx, |yaml, _| yaml.editor().clone());

    select(&editor, "revisionHistoryLimit: 10", cx);
    cx.simulate_input("revisionHistoryLimit: 5");
    services
        .request(Request::Scale {
            object: checkout(),
            replicas: 9,
        })
        .await
        .unwrap();
    settle(cx);

    let text = editor.read_with(cx, |editor, _| editor.text());
    assert!(
        text.contains("revisionHistoryLimit: 5"),
        "the edit in progress stays"
    );
    assert!(yaml.read_with(cx, |yaml, _| yaml.changed_underneath()));
    assert_eq!(detail(&services).await.replicas, Some(9));
}

fn credentials() -> ObjectRef {
    ObjectRef {
        context: ContextId::from("gke-prod-us-east1"),
        kind: KindId::new("", "v1", "secrets"),
        kind_name: "Secret".into(),
        namespace: "data".into(),
        name: "postgres-credentials".into(),
    }
}

async fn manifest_of(object: ObjectRef, services: &ServicesHandle) -> String {
    match services.request(Request::GetObject { object }).await {
        Ok(Response::Object(detail)) => detail.manifest,
        other => panic!("unexpected answer: {other:?}"),
    }
}

#[gpui::test]
async fn secret_values_are_edited_as_text(cx: &mut TestAppContext) {
    let (_, services, cx) = start(cx);
    let view = open(credentials(), "Data", cx);
    let data = view.read_with(cx, |view, _| view.data().unwrap());
    data.update(cx, |data, cx| data.reveal(cx));
    let editor = cx
        .update(|window, cx| data.update(cx, |data, cx| data.select_key("password", window, cx)))
        .unwrap();
    assert_eq!(editor.read_with(cx, |editor, _| editor.text()), "hunter2");
    let toml = data.read_with(cx, |data, cx| data.language_of("settings.toml", cx));
    assert_eq!(toml, Some(editor::Language::Toml));

    select(&editor, "hunter2", cx);
    cx.simulate_input("correct horse");
    assert!(data.read_with(cx, |data, cx| data.has_unsaved_changes(cx)));
    cx.simulate_keystrokes("secondary-s");
    settle(cx);
    assert!(data.read_with(cx, |data, _| data.is_reviewing()));
    assert!(
        manifest_of(credentials(), &services)
            .await
            .contains("aHVudGVyMg=="),
        "reviewing must change nothing"
    );

    data.update(cx, |data, cx| data.apply(cx));
    settle(cx);
    let saved = manifest_of(credentials(), &services).await;
    assert!(saved.contains("password: Y29ycmVjdCBob3JzZQ=="), "{saved}");
    assert!(
        saved.contains("username: YWRtaW4="),
        "other keys stay as they were"
    );
    assert!(!data.read_with(cx, |data, cx| data.has_unsaved_changes(cx)));
}

#[gpui::test]
fn the_list_of_keys_is_resized_by_its_divider(cx: &mut TestAppContext) {
    let (_, _, cx) = start(cx);
    cx.simulate_resize(size(px(1600.), px(900.)));
    let view = open(credentials(), "Data", cx);
    let data = view.read_with(cx, |view, _| view.data().unwrap());
    data.update(cx, |data, cx| data.reveal(cx));
    settle(cx);
    let width = |cx: &mut VisualTestContext| {
        cx.update(|_, cx| AppState::get(cx).settings.read(cx).get().data_keys_width)
    };
    let divider = cx
        .debug_bounds("keys divider")
        .expect("the divider is on screen");
    let start = divider.center();
    drag(
        divider.center(),
        divider.center() + point(px(100.), px(0.)),
        cx,
    );
    let wider = width(cx).expect("the width is remembered");
    assert!((wider - 340.).abs() < 2., "{wider}");

    // Never so wide that the value has less room than the list.
    let divider = cx.debug_bounds("keys divider").unwrap();
    drag(
        divider.center(),
        divider.center() + point(px(2000.), px(0.)),
        cx,
    );
    let widest = width(cx).unwrap();
    assert!(widest < 700., "{widest}");

    let at = cx.debug_bounds("keys divider").unwrap().center();
    cx.simulate_event(gpui::MouseDownEvent {
        position: at,
        button: MouseButton::Left,
        modifiers: Modifiers::default(),
        click_count: 2,
        first_mouse: false,
    });
    cx.simulate_event(gpui::MouseUpEvent {
        position: at,
        button: MouseButton::Left,
        modifiers: Modifiers::default(),
        click_count: 2,
    });
    assert_eq!(width(cx), None, "a double click puts it back");
    cx.run_until_parked();
    let back = cx.debug_bounds("keys divider").unwrap().center();
    assert!(
        (back.x - start.x).abs() < px(2.),
        "and the divider moves back on screen: {back:?}, from {start:?}"
    );
}

#[gpui::test]
fn keys_are_filtered_by_name(cx: &mut TestAppContext) {
    let (_, _, cx) = start(cx);
    let config = ObjectRef {
        kind: KindId::new("", "v1", "configmaps"),
        kind_name: "ConfigMap".into(),
        name: "checkout-config".into(),
        ..checkout()
    };
    let view = open(config, "Data", cx);
    let data = view.read_with(cx, |view, _| view.data().unwrap());
    let shown = |cx: &mut VisualTestContext| data.read_with(cx, |data, cx| data.shown_keys(cx));
    let filter = cx
        .debug_bounds("keys filter")
        .expect("the filter is on screen");
    cx.simulate_click(filter.center(), Modifiers::default());
    cx.simulate_input("CONF");
    assert_eq!(
        shown(cx),
        ["nginx.conf", "config.php"],
        "any case, anywhere in the name"
    );

    cx.simulate_keystrokes("enter");
    let editor = data.read_with(cx, gpui::Focusable::focus_handle);
    assert!(
        cx.update(|window, _| editor.is_focused(window)),
        "Enter opens the first match"
    );

    cx.simulate_click(filter.center(), Modifiers::default());
    cx.simulate_input("zzz");
    assert!(shown(cx).is_empty());
    cx.simulate_keystrokes("escape");
    assert_eq!(shown(cx).len(), 6, "Escape clears the filter");
}

#[gpui::test]
async fn removing_a_key_asks_first(cx: &mut TestAppContext) {
    let (_, services, cx) = start(cx);
    let config = ObjectRef {
        kind: KindId::new("", "v1", "configmaps"),
        kind_name: "ConfigMap".into(),
        name: "checkout-config".into(),
        ..checkout()
    };
    let view = open(config.clone(), "Data", cx);
    let data = view.read_with(cx, |view, _| view.data().unwrap());
    let keys = |cx: &mut VisualTestContext| data.read_with(cx, |data, cx| data.shown_keys(cx));
    let bin = |cx: &mut VisualTestContext| {
        cx.debug_bounds("remove key nginx.conf")
            .expect("each row has its own bin")
            .center()
    };

    let at = bin(cx);
    cx.simulate_mouse_move(at, None, Modifiers::default());
    cx.simulate_click(at, Modifiers::default());
    settle(cx);
    assert!(keys(cx).contains(&"nginx.conf".into()), "it asks first");
    cx.simulate_keystrokes("escape");
    settle(cx);
    assert!(keys(cx).contains(&"nginx.conf".into()));

    let at = bin(cx);
    cx.simulate_mouse_move(at, None, Modifiers::default());
    cx.simulate_click(at, Modifiers::default());
    settle(cx);
    cx.simulate_keystrokes("enter");
    settle(cx);
    assert!(!keys(cx).contains(&"nginx.conf".into()));
    assert!(data.read_with(cx, |data, cx| data.has_unsaved_changes(cx)));
    assert!(
        manifest_of(config, &services).await.contains("nginx.conf"),
        "nothing changes in the cluster before it is applied"
    );
}

#[gpui::test]
fn a_new_object_is_unsaved_only_while_it_differs(cx: &mut TestAppContext) {
    use crate::workspace::pane::Item;

    let (_, _, cx) = start(cx);
    cx.update(|window, cx| {
        shell::open_list(ListKey::kind("apps", "deployments"), None, window, cx)
    });
    settle(cx);
    click("create object", Modifiers::default(), cx);
    let view = cx.update(|_, cx| {
        let item = shell::workspace(cx).read(cx).active_item(cx).unwrap();
        item.view().downcast::<CreateView>().unwrap()
    });
    let unsaved =
        |cx: &mut VisualTestContext| view.read_with(cx, |view, cx| view.has_unsaved_changes(cx));
    assert!(!unsaved(cx), "the template alone is nothing to lose");

    // The placeholder name starts out selected.
    cx.simulate_input("web");
    assert!(unsaved(cx));
    assert!(unsaved(cx), "asked again without an edit");
    cx.simulate_keystrokes("secondary-z");
    assert!(!unsaved(cx), "undone back to the template");
}

#[gpui::test]
async fn objects_are_created_after_a_review(cx: &mut TestAppContext) {
    let (_, services, cx) = start(cx);
    cx.update(|window, cx| shell::open_list(ListKey::kind("", "configmaps"), None, window, cx));
    settle(cx);
    table(cx).update(cx, |table, cx| {
        let filters = Filters {
            namespaces: std::collections::BTreeSet::from(["shop".into()]),
            ..Filters::default()
        };
        table.set_filters(filters, cx)
    });
    settle(cx);
    click("create object", Modifiers::default(), cx);
    let view = cx.update(|_, cx| {
        let item = shell::workspace(cx).read(cx).active_item(cx).unwrap();
        item.view().downcast::<CreateView>().unwrap()
    });
    assert_eq!(view.read_with(cx, |view, _| view.mode()), Mode::Form);

    // The placeholder name starts out selected in the form, ready to be typed over.
    cx.simulate_input("greetings");
    let keys = view.read_with(cx, |view, _| view.keys().unwrap());
    let value = cx
        .update(|window, cx| keys.update(cx, |keys, cx| keys.select_key("key", window, cx)))
        .unwrap();
    select(&value, "value", cx);
    cx.simulate_input("world");
    click("field labels", Modifiers::default(), cx);
    cx.simulate_input("app=greeter,tier=web");
    cx.simulate_keystrokes("enter");
    assert!(
        cx.debug_bounds("label app=greeter").is_some(),
        "each label is a chip"
    );

    // The YAML says the same, and changes made there come back to the form.
    let mode = |mode, cx: &mut VisualTestContext| {
        view.update_in(cx, |view, window, cx| view.switch_mode(mode, window, cx));
    };
    mode(Mode::Yaml, cx);
    let editor = view.read_with(cx, |view, _| view.editor().clone());
    let text = editor.read_with(cx, |editor, _| editor.text());
    assert!(text.contains("kind: ConfigMap\n"), "{text}");
    assert!(text.contains("  name: greetings\n"), "{text}");
    assert!(
        text.contains("  labels:\n    app: greeter\n    tier: web\n"),
        "{text}"
    );
    assert!(
        text.contains("  namespace: shop\n"),
        "the list's namespace: {text}"
    );
    select(&editor, "key: world", cx);
    cx.simulate_input("hello: world");
    mode(Mode::Form, cx);
    let shown = keys.read_with(cx, |keys, _| keys.shown_keys());
    assert_eq!(shown, ["hello"]);
    settle(cx);
    assert!(cx.debug_bounds("label tier=web").is_some(), "back as chips");

    cx.simulate_keystrokes("secondary-s");
    settle(cx);
    assert!(
        view.read_with(cx, |view, _| view.is_reviewing()),
        "{:?}",
        view.read_with(cx, |view, _| view.error())
    );
    let greetings = ObjectRef {
        kind: KindId::new("", "v1", "configmaps"),
        kind_name: "ConfigMap".into(),
        name: "greetings".into(),
        ..checkout()
    };
    let missing = services
        .request(Request::GetObject {
            object: greetings.clone(),
        })
        .await;
    assert!(missing.is_err(), "reviewing creates nothing");

    view.update_in(cx, |view, window, cx| view.create(window, cx));
    settle(cx);
    assert!(
        manifest_of(greetings.clone(), &services)
            .await
            .contains("hello: world")
    );
    let front = cx.update(|_, cx| {
        let item = shell::workspace(cx).read(cx).active_item(cx).unwrap();
        item.view().downcast::<ObjectView>().ok()
    });
    assert!(front.is_some(), "the new object opens in the tab's place");

    // Making it again is refused, and says why.
    let again = services
        .request(Request::Create {
            context: ContextId::from("gke-staging"),
            kind: KindId::new("", "v1", "configmaps"),
            manifest: "metadata:\n  name: greetings\n  namespace: shop\n".into(),
            dry_run: true,
        })
        .await;
    let error = again.expect_err("the name is taken");
    assert!(
        error.message.contains("already exists"),
        "{}",
        error.message
    );
}

#[gpui::test]
async fn secrets_are_written_in_a_form(cx: &mut TestAppContext) {
    let (_, services, cx) = start(cx);
    cx.update(|window, cx| shell::open_list(ListKey::kind("", "secrets"), None, window, cx));
    settle(cx);
    click("create object", Modifiers::default(), cx);
    let view = cx.update(|_, cx| {
        let item = shell::workspace(cx).read(cx).active_item(cx).unwrap();
        item.view().downcast::<CreateView>().unwrap()
    });
    cx.simulate_input("site-tls");

    click("secret type", Modifiers::default(), cx);
    let tls = cx
        .debug_bounds("menu kubernetes.io/tls")
        .expect("the usual types are offered");
    cx.simulate_click(tls.center(), Modifiers::default());
    settle(cx);
    let keys = view.read_with(cx, |view, _| view.keys().unwrap());
    let shown = keys.read_with(cx, |keys, _| keys.shown_keys());
    assert_eq!(
        shown,
        ["tls.crt", "tls.key"],
        "the type's keys replace the example"
    );

    let certificate = cx
        .update(|window, cx| keys.update(cx, |keys, cx| keys.select_key("tls.crt", window, cx)))
        .unwrap();
    certificate.update(cx, |editor, cx| editor.replace(0..0, "PEM", cx));
    cx.simulate_keystrokes("secondary-s");
    settle(cx);
    assert!(
        view.read_with(cx, |view, _| view.is_reviewing()),
        "{:?}",
        view.read_with(cx, |view, _| view.error())
    );
    view.update_in(cx, |view, window, cx| view.create(window, cx));
    settle(cx);

    let created = ObjectRef {
        context: ContextId::from("gke-staging"),
        kind: KindId::new("", "v1", "secrets"),
        kind_name: "Secret".into(),
        namespace: "default".into(),
        name: "site-tls".into(),
    };
    let manifest = manifest_of(created, &services).await;
    assert!(manifest.contains("type: kubernetes.io/tls"), "{manifest}");
    // Stored encoded, as the cluster stores Secrets.
    assert!(manifest.contains("tls.crt: UEVN"), "{manifest}");
}

#[gpui::test]
fn the_namespace_field_suggests_the_clusters_namespaces(cx: &mut TestAppContext) {
    let (_, _, cx) = start(cx);
    cx.update(|window, cx| shell::open_list(ListKey::kind("", "configmaps"), None, window, cx));
    settle(cx);
    click("create object", Modifiers::default(), cx);
    let view = cx.update(|_, cx| {
        let item = shell::workspace(cx).read(cx).active_item(cx).unwrap();
        item.view().downcast::<CreateView>().unwrap()
    });
    let namespace = |cx: &mut VisualTestContext| {
        view.read_with(cx, |view, cx| view.namespace_text(cx).unwrap())
    };
    assert!(
        cx.debug_bounds("namespace problem").is_none(),
        "default exists"
    );

    // Reached with Tab, it lists every namespace, the chosen one first.
    // Focus is only reported to a window that has it, as on a real desktop.
    cx.update(|window, _| window.activate_window());
    cx.simulate_keystrokes("tab");
    settle(cx);
    let suggestions = view.read_with(cx, |view, cx| view.namespace_suggestions(cx));
    assert_eq!(
        suggestions.first().map(|label| &**label),
        Some("default"),
        "{suggestions:?}"
    );
    assert!(suggestions.len() > 3, "{suggestions:?}");
    cx.simulate_keystrokes("escape");

    click("field namespace", Modifiers::default(), cx);
    cx.simulate_keystrokes("secondary-a");
    cx.simulate_input("sho");
    settle(cx);
    cx.simulate_keystrokes("enter");
    assert_eq!(namespace(cx), "shop", "Enter takes the suggestion");
    assert!(cx.debug_bounds("namespace problem").is_none());

    cx.simulate_keystrokes("secondary-a");
    cx.simulate_input("nowhere");
    cx.simulate_keystrokes("escape");
    settle(cx);
    assert!(
        cx.debug_bounds("namespace problem").is_some(),
        "a namespace the cluster doesn't have is pointed out"
    );
}

#[gpui::test]
fn the_yaml_suggests_and_checks_the_namespace(cx: &mut TestAppContext) {
    let (_, _, cx) = start(cx);
    cx.update(|window, _| window.activate_window());
    cx.update(|window, cx| shell::open_list(ListKey::kind("", "configmaps"), None, window, cx));
    settle(cx);
    click("create object", Modifiers::default(), cx);
    let view = cx.update(|_, cx| {
        let item = shell::workspace(cx).read(cx).active_item(cx).unwrap();
        item.view().downcast::<CreateView>().unwrap()
    });
    view.update_in(cx, |view, window, cx| {
        view.switch_mode(Mode::Yaml, window, cx)
    });
    let editor = view.read_with(cx, |view, _| view.editor().clone());

    select(&editor, "namespace: default", cx);
    cx.simulate_input("namespace: sho");
    settle(cx);
    let suggestions = editor.read_with(cx, |editor, _| editor.suggestions());
    assert_eq!(
        suggestions.first().map(|label| &**label),
        Some("shop"),
        "{suggestions:?}"
    );
    cx.simulate_keystrokes("enter");
    let text = editor.read_with(cx, |editor, _| editor.text());
    assert!(text.contains("  namespace: shop\n"), "{text}");

    select(&editor, "namespace: shop", cx);
    cx.simulate_input("namespace: nowhere");
    cx.simulate_keystrokes("escape");
    settle(cx);
    let problems = editor.read_with(cx, |editor, _| editor.diagnostics().to_vec());
    assert!(
        problems
            .iter()
            .any(|problem| problem.message.contains("has no namespace nowhere")),
        "{problems:?}"
    );
}

#[gpui::test]
fn the_form_has_two_columns_where_they_fit(cx: &mut TestAppContext) {
    let (_, _, cx) = start(cx);
    cx.simulate_resize(size(px(1600.), px(900.)));
    cx.update(|window, cx| shell::open_list(ListKey::kind("", "secrets"), None, window, cx));
    settle(cx);
    click("create object", Modifiers::default(), cx);
    let at = |name: &'static str, cx: &mut VisualTestContext| {
        cx.debug_bounds(name)
            .expect("the field is on screen")
            .origin
    };
    let (name, namespace) = (at("field name", cx), at("field namespace", cx));
    assert_eq!(name.y, namespace.y, "side by side");
    assert!(namespace.x > name.x);
    assert_eq!(at("field labels", cx).y, at("secret type", cx).y);

    cx.simulate_resize(size(px(760.), px(900.)));
    settle(cx);
    let (name, namespace) = (at("field name", cx), at("field namespace", cx));
    assert!(namespace.y > name.y, "one above the other when narrow");
    assert_eq!(name.x, namespace.x);
}

#[gpui::test]
fn the_workloads_list_asks_which_kind_to_create(cx: &mut TestAppContext) {
    let (_, _, cx) = start(cx);
    click("create object", Modifiers::default(), cx);
    let item = cx
        .debug_bounds("menu Deployment")
        .expect("the menu offers the workload kinds");
    assert!(cx.debug_bounds("menu CronJob").is_some());
    cx.simulate_click(item.center(), Modifiers::default());
    settle(cx);
    let title = cx.update(|_, cx| {
        let item = shell::workspace(cx).read(cx).active_item(cx).unwrap();
        item.title(cx)
    });
    assert_eq!(title, "New Deployment");
}

#[gpui::test]
fn config_files_are_recognised(cx: &mut TestAppContext) {
    let (_, _, cx) = start(cx);
    let config = ObjectRef {
        kind: KindId::new("", "v1", "configmaps"),
        kind_name: "ConfigMap".into(),
        name: "checkout-config".into(),
        ..checkout()
    };
    let view = open(config, "Data", cx);
    let data = view.read_with(cx, |view, _| view.data().unwrap());
    let languages = data.read_with(cx, |data, cx| {
        [
            "application.yaml",
            "features.json",
            "nginx.conf",
            "entrypoint.sh",
            ".htaccess",
            "config.php",
        ]
        .map(|key| data.language_of(key, cx))
    });
    use editor::Language::*;
    assert_eq!(
        languages,
        [
            Some(Yaml),
            Some(Json),
            Some(Nginx),
            Some(Shell),
            Some(Apache),
            Some(Php)
        ]
    );
}

#[gpui::test]
fn editors_have_a_menu_on_right_click(cx: &mut TestAppContext) {
    let (_, _, cx) = start(cx);
    let view = open(checkout(), "YAML", cx);
    let editor = view.read_with(cx, |view, cx| {
        view.yaml().unwrap().read(cx).editor().clone()
    });
    let right_click = |at: Point<Pixels>, cx: &mut VisualTestContext| {
        cx.simulate_mouse_down(at, MouseButton::Right, Modifiers::default());
        cx.simulate_mouse_up(at, MouseButton::Right, Modifiers::default());
        settle(cx);
    };
    let choose = |label: &'static str, cx: &mut VisualTestContext| {
        let selector: &'static str = Box::leak(format!("menu {label}").into_boxed_str());
        let item = cx.debug_bounds(selector).expect("the menu offers it");
        cx.simulate_click(item.center(), Modifiers::default());
        settle(cx);
    };
    let inside = editor.read_with(cx, |editor, _| editor.text().len() / 2);
    let at = cx
        .update(|_, cx| editor.read(cx).caret_position(inside))
        .expect("the text is on screen");

    right_click(at, cx);
    choose("Select all", cx);
    let (selected, text) =
        editor.read_with(cx, |editor, _| (editor.selection().range(), editor.text()));
    assert_eq!(selected, 0..text.len());
    right_click(at, cx);
    choose("Copy", cx);
    let copied = cx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()));
    assert_eq!(copied.as_deref(), Some(text.as_str()));

    // A text field in a list gets the same menu, not the list's.
    cx.update(|window, cx| shell::open_list(ListKey::kind("", "pods"), None, window, cx));
    settle(cx);
    let filter = cx
        .debug_bounds("filter input")
        .expect("the filter is on screen");
    right_click(filter.center(), cx);
    assert!(cx.debug_bounds("menu Paste").is_some());
    assert!(
        cx.debug_bounds("menu Find…").is_none(),
        "a field has no find"
    );
}

fn right_click(at: Point<Pixels>, cx: &mut VisualTestContext) {
    cx.simulate_mouse_down(at, MouseButton::Right, Modifiers::default());
    cx.simulate_mouse_up(at, MouseButton::Right, Modifiers::default());
    settle(cx);
}

/// Whether the open menu offers `label`, and whether it can be chosen.
fn menu_item(label: &str, cx: &mut VisualTestContext) -> Option<Bounds<Pixels>> {
    let selector: &'static str = Box::leak(format!("menu {label}").into_boxed_str());
    cx.debug_bounds(selector)
}

fn clipboard(cx: &mut VisualTestContext) -> String {
    cx.read_from_clipboard()
        .and_then(|item| item.text())
        .unwrap_or_default()
}

#[gpui::test]
fn logs_copy_from_a_right_click(cx: &mut TestAppContext) {
    let (_, _, cx) = start(cx);
    cx.simulate_resize(size(px(1600.), px(900.)));
    let view = open(checkout(), "Logs", cx);
    let logs = view.read_with(cx, |view, _| view.logs().unwrap());
    let line = (0..1000)
        .find_map(|index| {
            let selector: &'static str = Box::leak(format!("log text {index}").into_boxed_str());
            cx.debug_bounds(selector)
        })
        .expect("some lines are on screen");
    let at = line.center() + point(px(0.), px(60.));

    right_click(at, cx);
    let select_all = menu_item("Select all", cx).expect("logs offer Select all");
    assert!(menu_item("Copy", cx).is_some(), "and Copy");
    cx.simulate_click(select_all.center(), Modifiers::default());
    settle(cx);
    right_click(at, cx);
    let copy = menu_item("Copy", cx).unwrap();
    cx.simulate_click(copy.center(), Modifiers::default());
    settle(cx);
    let copied = clipboard(cx);
    let first = logs.read_with(cx, |logs, _| logs.shown(0).unwrap().to_string());
    assert!(copied.starts_with(&first), "every line: {copied:?}");
    assert!(copied.lines().count() > 3);
}

#[gpui::test]
fn text_that_cannot_be_selected_copies_from_a_right_click(cx: &mut TestAppContext) {
    let (_, _, cx) = start(cx);
    open(checkout(), "Overview", cx);
    settle(cx);
    let title = cx.debug_bounds("page title").expect("the page has a title");
    right_click(title.center(), cx);
    let copy = menu_item("Copy", cx).expect("the title offers Copy");
    cx.simulate_click(copy.center(), Modifiers::default());
    settle(cx);
    assert_eq!(clipboard(cx), "checkout");
    assert!(menu_item("Copy", cx).is_none());
}

#[gpui::test]
fn long_log_lines_can_be_read_to_their_end(cx: &mut TestAppContext) {
    let (_, _, cx) = start(cx);
    let window = size(px(900.), px(700.));
    cx.simulate_resize(window);
    let view = open(checkout(), "Logs", cx);
    let logs = view.read_with(cx, |view, _| view.logs().unwrap());
    settle(cx);
    let on_screen = |cx: &mut VisualTestContext| {
        (0..200)
            .rev()
            .find_map(|index| {
                let name: &'static str = Box::leak(format!("log text {index}").into_boxed_str());
                let long = logs.read_with(cx, |logs, _| {
                    logs.shown(index).is_some_and(|text| text.len() > 200)
                });
                cx.debug_bounds(name)
                    .filter(|_| long)
                    .map(|bounds| (index, bounds))
            })
            .expect("a long line is on screen")
    };

    let (index, first) = on_screen(cx);
    let second: &'static str = Box::leak(format!("log text {index} row 1").into_boxed_str());
    let second = cx.debug_bounds(second).expect("the line takes two rows");
    assert_eq!(second.left(), first.left());
    assert!(first.right() <= window.width && second.right() <= window.width);

    // What was selected over several rows is still one line.
    let last = logs.read_with(cx, |logs, _| logs.shown(index).unwrap().to_string());
    cx.simulate_event(gpui::MouseDownEvent {
        position: second.center(),
        button: MouseButton::Left,
        modifiers: Modifiers::default(),
        click_count: 3,
        first_mouse: false,
    });
    cx.simulate_mouse_up(second.center(), MouseButton::Left, Modifiers::default());
    cx.simulate_keystrokes("secondary-c");
    assert_eq!(clipboard(cx), last);

    // Without wrapping, the line runs off the side until scrolled to.
    click("toggle wrap", Modifiers::default(), cx);
    settle(cx);
    let (_, line) = on_screen(cx);
    assert!(line.right() > window.width);
    for touch_phase in [TouchPhase::Started, TouchPhase::Moved] {
        cx.simulate_event(ScrollEvent {
            position: point(px(700.), px(500.)),
            delta: ScrollDelta::Pixels(point(px(-5000.), px(0.))),
            touch_phase,
            ..Default::default()
        });
        settle(cx);
    }
    let (_, line) = on_screen(cx);
    assert!(line.right() <= window.width, "{line:?}");
}

#[gpui::test]
fn the_terminal_copies_and_pastes_from_a_right_click(cx: &mut TestAppContext) {
    let (_, _, cx) = start(cx);
    let pods = cx.update(|_, cx| {
        AppState::get(cx)
            .resources
            .clone()
            .update(cx, |resources, cx| {
                resources.list(&ListKey::kind("", "pods"), cx)
            })
    });
    settle(cx);
    let pod = pods.read_with(cx, |pods, _| pods.entries()[0].row.object.clone());
    let view = open(pod, "Shell", cx);
    let terminal = view.read_with(cx, |view, _| view.terminal().unwrap());
    let screen = |cx: &mut VisualTestContext| terminal.read_with(cx, |view, _| view.contents());
    let area = cx
        .debug_bounds("terminal")
        .expect("the terminal is on screen");

    cx.write_to_clipboard(gpui::ClipboardItem::new_string("whoami\n".into()));
    right_click(area.center(), cx);
    let paste = menu_item("Paste", cx).expect("the terminal offers Paste");
    cx.simulate_click(paste.center(), Modifiers::default());
    settle(cx);
    assert!(screen(cx).contains("whoami\napp\n"), "{}", screen(cx));

    // Copy takes what was dragged over.
    let top = area.origin + point(px(12.), px(12.));
    drag(top, top + point(px(300.), px(0.)), cx);
    right_click(area.center(), cx);
    let copy = menu_item("Copy", cx).expect("and Copy");
    cx.simulate_click(copy.center(), Modifiers::default());
    settle(cx);
    let copied = clipboard(cx);
    assert!(!copied.trim().is_empty());
    assert!(screen(cx).contains(copied.trim()), "{copied:?}");
}

#[gpui::test]
fn simple_objects_show_their_contents_on_the_overview(cx: &mut TestAppContext) {
    let (_, _, cx) = start(cx);
    cx.simulate_resize(size(px(1600.), px(900.)));
    let tabs = |cx: &mut VisualTestContext| {
        ["Overview", "Data", "YAML", "Events"]
            .into_iter()
            .filter(|name| {
                let selector: &'static str = Box::leak(format!("page tab {name}").into_boxed_str());
                cx.debug_bounds(selector).is_some()
            })
            .collect::<Vec<_>>()
    };
    let object = |plural: &str, kind_name: &str, name: &str| ObjectRef {
        kind: KindId::new("", "v1", plural),
        kind_name: kind_name.into(),
        name: name.into(),
        ..checkout()
    };

    // A ConfigMap's keys are on its overview; its manifest keeps a tab.
    let view = open(
        object("configmaps", "ConfigMap", "checkout-config"),
        "Overview",
        cx,
    );
    assert_eq!(tabs(cx), ["Overview", "YAML", "Events"]);
    assert!(view.read_with(cx, |view, _| view.data().is_some()));
    assert!(
        cx.debug_bounds("keys filter").is_some(),
        "the keys are shown"
    );

    // Something with only metadata shows its manifest there instead.
    let view = open(
        object("serviceaccounts", "ServiceAccount", "default"),
        "Overview",
        cx,
    );
    assert_eq!(tabs(cx), ["Overview", "Events"]);
    assert!(view.read_with(cx, |view, _| view.yaml().is_some()));
    // Asking for the YAML tab goes to where the YAML is.
    cx.update(|window, cx| show_tab(&view, "YAML", window, cx));
    settle(cx);
    assert_eq!(tabs(cx), ["Overview", "Events"]);

    // A workload has plenty of its own to show, so its YAML stays on a tab.
    open(checkout(), "Overview", cx);
    assert!(tabs(cx).contains(&"YAML"));
}

fn forwards(cx: &mut VisualTestContext) -> Vec<services_api::PortForward> {
    cx.update(|_, cx| AppState::get(cx).forwards.read(cx).list().to_vec())
}

fn open_dialog(cx: &mut VisualTestContext) -> Entity<ForwardDialog> {
    let dialog = cx.update(|_, cx| crate::overlays::dialog::<ForwardDialog>(cx));
    dialog.expect("the dialog is open")
}

#[gpui::test]
fn a_workloads_port_is_forwarded_from_its_page(cx: &mut TestAppContext) {
    let (_, _, cx) = start(cx);
    cx.simulate_resize(size(px(1600.), px(900.)));
    open(checkout(), "Overview", cx);
    // As the page's Forward port button does: the port is read from the manifest.
    cx.update(|window, cx| crate::views::port_forward::open(Some(checkout()), None, window, cx));
    settle(cx);
    let dialog = open_dialog(cx);
    let (_, port, _) = dialog.read_with(cx, |dialog, _| dialog.fields());
    assert_eq!(port.read_with(cx, |field, _| field.text()), "8080");
    assert_eq!(
        dialog.read_with(cx, |dialog, _| dialog.protocol()),
        services_api::ForwardProtocol::Http,
        "8080 is usually spoken to over HTTP"
    );

    dialog.update(cx, |dialog, cx| dialog.start(cx));
    settle(cx);
    let started = forwards(cx);
    assert_eq!(started.len(), 1);
    assert!(
        started[0].pod.starts_with("checkout-"),
        "{}",
        started[0].pod
    );
    assert_eq!(started[0].pod_port, 8080);
    assert!(
        cx.update(|_, cx| crate::overlays::dialog::<ForwardDialog>(cx))
            .is_none(),
        "it closes"
    );

    // The title bar lists it, and stopping it there ends it.
    click("port forwards", Modifiers::default(), cx);
    let address = format!("forward localhost:{}", started[0].local_port);
    let selector: &'static str = Box::leak(address.into_boxed_str());
    assert!(cx.debug_bounds(selector).is_some(), "the panel lists it");
    let id = started[0].id.clone();
    cx.update(|_, cx| {
        let forwards = AppState::get(cx).forwards.clone();
        forwards.update(cx, |forwards, cx| forwards.stop(&id, cx));
    });
    settle(cx);
    assert!(forwards(cx).is_empty());
}

#[gpui::test]
fn a_services_port_goes_to_its_pods(cx: &mut TestAppContext) {
    let (_, _, cx) = start(cx);
    cx.simulate_resize(size(px(1600.), px(900.)));
    let service = ObjectRef {
        kind: KindId::new("", "v1", "services"),
        kind_name: "Service".into(),
        ..checkout()
    };
    open(service, "Overview", cx);
    click("forward port 80/TCP", Modifiers::default(), cx);
    let dialog = open_dialog(cx);
    dialog.update(cx, |dialog, cx| dialog.start(cx));
    settle(cx);
    let started = forwards(cx);
    assert_eq!((started[0].spec.port, started[0].pod_port), (80, 8080));
}

#[gpui::test]
fn any_target_can_be_forwarded_to_a_chosen_port(cx: &mut TestAppContext) {
    let (_, _, cx) = start(cx);
    cx.update(|window, cx| crate::views::port_forward::open(None, None, window, cx));
    settle(cx);
    let dialog = open_dialog(cx);
    let (target, port, local) = dialog.read_with(cx, |dialog, _| dialog.fields());
    target.update(cx, |field, cx| field.set_text("Service shop/checkout", cx));
    settle(cx);
    assert_eq!(
        port.read_with(cx, |field, _| field.text()),
        "80",
        "its port is offered"
    );
    dialog.update(cx, |dialog, cx| dialog.choose_local(false, cx));
    local.update(cx, |field, cx| field.set_text("18080", cx));
    dialog.update(cx, |dialog, cx| dialog.start(cx));
    settle(cx);
    assert_eq!(forwards(cx)[0].local_port, 18080);

    // A port already taken is refused, and the dialog says why.
    cx.update(|window, cx| crate::views::port_forward::open(None, None, window, cx));
    settle(cx);
    let dialog = open_dialog(cx);
    let (target, _, local) = dialog.read_with(cx, |dialog, _| dialog.fields());
    target.update(cx, |field, cx| field.set_text("Service shop/checkout", cx));
    settle(cx);
    dialog.update(cx, |dialog, cx| dialog.choose_local(false, cx));
    local.update(cx, |field, cx| field.set_text("18080", cx));
    dialog.update(cx, |dialog, cx| dialog.start(cx));
    settle(cx);
    assert_eq!(forwards(cx).len(), 1);
    assert!(
        cx.update(|_, cx| crate::overlays::dialog::<ForwardDialog>(cx))
            .is_some(),
        "it stays open"
    );
}

#[gpui::test]
fn completion_comes_from_the_schema(cx: &mut TestAppContext) {
    let (_, _, cx) = start(cx);
    let view = open(checkout(), "YAML", cx);
    let editor = view.read_with(cx, |view, cx| {
        view.yaml().unwrap().read(cx).editor().clone()
    });
    select(&editor, "  revisionHistoryLimit: 10", cx);
    cx.simulate_input("  minRea");
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    let text = editor.read_with(cx, |editor, _| editor.text());
    assert!(text.contains("  minReadySeconds: \n"), "{text}");
}

#[gpui::test]
fn a_workload_opens_a_shell_in_one_of_its_pods(cx: &mut TestAppContext) {
    let (_, _, cx) = start(cx);
    let row = cx
        .debug_bounds("row checkout")
        .expect("the row is on screen");
    let at = row.origin + point(px(40.), px(10.));
    cx.simulate_mouse_down(at, MouseButton::Right, Modifiers::default());
    cx.simulate_mouse_up(at, MouseButton::Right, Modifiers::default());
    settle(cx);
    let item = cx
        .debug_bounds("menu Open shell")
        .expect("the menu offers a shell");
    cx.simulate_click(item.center(), Modifiers::default());
    settle(cx);

    assert_eq!(panes(cx), [vec!["All workloads"], vec!["checkout"]]);
    let view = cx.update(|_, cx| {
        let item = shell::workspace(cx).read(cx).active_item(cx).unwrap();
        item.view().downcast::<ObjectView>().unwrap()
    });
    let terminal = view
        .read_with(cx, |view, _| view.terminal())
        .expect("the shell tab is open");
    let pod = terminal.read_with(cx, |terminal, _| terminal.pod().clone());
    assert_eq!(&*pod.kind_name, "Pod");
    assert!(pod.name.starts_with("checkout-"), "{}", pod.name);
    cx.simulate_keystrokes("w h o a m i enter");
    settle(cx);
    let screen = terminal.read_with(cx, |terminal, _| terminal.contents());
    assert!(screen.contains("whoami\napp\n"), "{screen}");
}

#[gpui::test]
fn a_shell_echoes_what_is_typed(cx: &mut TestAppContext) {
    let (_, _, cx) = start(cx);
    let pods = cx.update(|_, cx| {
        AppState::get(cx)
            .resources
            .clone()
            .update(cx, |resources, cx| {
                resources.list(&ListKey::kind("", "pods"), cx)
            })
    });
    settle(cx);
    let pod = pods.read_with(cx, |pods, _| pods.entries()[0].row.object.clone());
    let view = open(pod, "Shell", cx);
    cx.simulate_keystrokes("w h o a m i enter");
    settle(cx);
    let screen = view.read_with(cx, |view, cx| view.terminal().unwrap().read(cx).contents());
    assert!(screen.contains("whoami\napp\n"), "{screen}");

    // An accent made of two keys, as a dead key or an input method would send it.
    let terminal = view.read_with(cx, |view, _| view.terminal().unwrap());
    terminal.update_in(cx, |terminal, window, cx| {
        terminal.replace_and_mark_text_in_range(None, "´", None, window, cx)
    });
    settle(cx);
    let contents = |cx: &mut VisualTestContext| terminal.read_with(cx, |view, _| view.contents());
    assert!(!contents(cx).contains('´'), "unfinished text stays here");
    terminal.update_in(cx, |terminal, window, cx| {
        terminal.replace_text_in_range(None, "é", window, cx)
    });
    settle(cx);
    assert!(contents(cx).contains('é'));
}

#[gpui::test]
fn a_node_opens_a_shell_on_itself(cx: &mut TestAppContext) {
    let (_, _, cx) = start(cx);
    let nodes = cx.update(|_, cx| {
        AppState::get(cx)
            .resources
            .clone()
            .update(cx, |resources, cx| {
                resources.list(&ListKey::kind("", "nodes"), cx)
            })
    });
    settle(cx);
    let node = nodes.read_with(cx, |nodes, _| nodes.entries()[0].row.object.clone());
    let view = open(node.clone(), "Shell", cx);
    let terminal = view
        .read_with(cx, |view, _| view.terminal())
        .expect("nodes have a shell tab");
    assert_eq!(
        terminal.read_with(cx, |terminal, _| terminal.pod().clone()),
        node
    );
    cx.simulate_keystrokes("w h o a m i enter");
    settle(cx);
    let screen = terminal.read_with(cx, |terminal, _| terminal.contents());
    assert!(screen.contains(&format!("root@{}", node.name)), "{screen}");
    assert!(screen.contains("whoami\nroot\n"), "{screen}");
}

#[gpui::test]
fn the_palette_opens_what_it_finds(cx: &mut TestAppContext) {
    let (_, _, cx) = start(cx);
    cx.simulate_keystrokes("secondary-k");
    cx.run_until_parked();
    cx.simulate_input("configmaps");
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    settle(cx);
    let title = cx.update(|_, cx| {
        shell::workspace(cx)
            .read(cx)
            .active_item(cx)
            .map(|item| item.title(cx).to_string())
    });
    assert_eq!(title.as_deref(), Some("ConfigMaps"));
}

#[gpui::test]
fn the_theme_follows_the_system_until_one_is_chosen(cx: &mut TestAppContext) {
    let (_, _, cx) = start(cx);
    assert!(crate::theme::is_light(), "test windows are light");
    let background = |cx: &mut VisualTestContext| cx.update(|_, _| crate::theme::background());
    let light_background = background(cx);

    cx.simulate_keystrokes("secondary-k");
    cx.run_until_parked();
    cx.simulate_input("theme: dark");
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    settle(cx);
    let chosen = cx.update(|_, cx| AppState::get(cx).settings.read(cx).get().theme);
    assert_eq!(chosen, crate::theme::Appearance::Dark);
    assert!(!crate::theme::is_light());
    assert_ne!(background(cx), light_background);

    // An open shell is drawn again, with the colours of the theme it changed to.
    let view = open(checkout(), "Shell", cx);
    settle(cx);
    cx.update(|_, cx| {
        AppState::get(cx)
            .settings
            .clone()
            .update(cx, |settings, cx| {
                settings.update(cx, |settings| {
                    settings.theme = crate::theme::Appearance::System
                })
            })
    });
    settle(cx);
    assert!(crate::theme::is_light(), "back to the system's");
    assert_eq!(background(cx), light_background);
    drop(view);
}

#[gpui::test]
fn helm_releases_are_listed_and_opened(cx: &mut TestAppContext) {
    let (_, _, cx) = start(cx);
    let releases = Destination::List(ListKey::kind("helm.sh", "releases"));
    cx.update(|window, cx| shell::navigate(releases, false, window, cx));
    settle(cx);
    assert_eq!(panes(cx), [["Releases"]]);
    let names = shown(cx);
    for name in ["prometheus", "grafana", "cert-manager", "redis"] {
        assert!(
            names.iter().any(|shown| shown == name),
            "{name} in {names:?}"
        );
    }

    click_row("row grafana", cx);
    let view = cx.update(|_, cx| {
        let item = shell::workspace(cx).read(cx).active_item(cx).unwrap();
        item.view()
            .downcast::<crate::views::helm_release_view::HelmReleaseView>()
            .expect("the release opens in a view of its own")
    });
    assert_eq!(panes(cx), [vec!["Releases"], vec!["grafana"]]);
    let release = view.read_with(cx, |view, _| view.release().cloned().expect("it was read"));
    assert_eq!(release.chart, "grafana");
    assert_eq!(release.history[0].revision, release.revision);
    let made = release.resources[0].clone();
    assert_eq!((&*made.kind_name, &*made.name), ("Deployment", "grafana"));

    cx.update(|window, cx| {
        view.update(cx, |view, cx| {
            view.select(crate::views::helm_release_view::Tab::Values, window, cx)
        })
    });
    settle(cx);
    assert!(cx.debug_bounds("page tab Values").is_some());

    // What it made opens as any object does.
    cx.update(|window, cx| shell::show_object(made.clone(), window, cx));
    settle(cx);
    assert_eq!(active_object(cx), made);
}

#[gpui::test]
fn a_helm_release_is_rolled_back_then_uninstalled(cx: &mut TestAppContext) {
    let (_, _, cx) = start(cx);
    let releases = ListKey::kind("helm.sh", "releases");
    cx.update(|window, cx| shell::navigate(Destination::List(releases.clone()), false, window, cx));
    settle(cx);
    click_row("row grafana", cx);
    let view = cx.update(|_, cx| {
        let item = shell::workspace(cx).read(cx).active_item(cx).unwrap();
        item.view()
            .downcast::<crate::views::helm_release_view::HelmReleaseView>()
            .unwrap()
    });
    let release =
        |cx: &mut VisualTestContext| view.read_with(cx, |view, _| view.release().cloned());
    let before = release(cx).expect("it was read");
    let context = view.read_with(cx, |view, _| view.object().context.clone());
    // The row of this release in this context, as the list shows it.
    let listed = |cx: &mut VisualTestContext| {
        cx.update(|_, cx| {
            let list = AppState::get(cx)
                .resources
                .read(cx)
                .open_list(&releases)
                .unwrap();
            let entries = list.read(cx).entries();
            entries
                .iter()
                .find(|entry| {
                    entry.row.object.context == context && &*entry.row.object.name == "grafana"
                })
                .map(|entry| entry.cell("Revision").to_string())
        })
    };
    assert_eq!(listed(cx), Some(before.revision.to_string()));

    let earlier = before.revision - 1;
    view.update(cx, |view, cx| view.roll_back(earlier, cx));
    settle(cx);
    let after = release(cx).expect("still there");
    assert_eq!(
        after.revision,
        before.revision + 1,
        "a rollback is a new revision"
    );
    assert_eq!(
        after.history[0].description,
        format!("Rollback to {earlier}")
    );
    assert_eq!(
        listed(cx),
        Some(after.revision.to_string()),
        "the list follows"
    );

    view.update(cx, |view, cx| view.uninstall(cx));
    settle(cx);
    assert!(
        release(cx).is_some(),
        "the last known state stays on screen"
    );
    assert!(cx.debug_bounds("page tab History").is_some());
    assert_eq!(listed(cx), None, "it is gone from the list");
}

/// Reading a view while it is being updated panics, and only real input finds where that happens.
#[gpui::test]
#[ignore = "takes a minute"]
fn nothing_panics_wherever_one_clicks(cx: &mut TestAppContext) {
    let (_, _, cx) = start(cx);
    let sweep = |label: &str, cx: &mut VisualTestContext, show: &dyn Fn(&mut VisualTestContext)| {
        let size = cx.update(|window, _| window.viewport_size());
        for button in [MouseButton::Left, MouseButton::Right, MouseButton::Middle] {
            for column in 0..28 {
                for row in 0..36 {
                    let at = point(
                        size.width * ((column as f32 + 0.5) / 28.),
                        size.height * ((row as f32 + 0.5) / 36.),
                    );
                    log::debug!("{label}: {button:?} at {at:?}");
                    cx.simulate_mouse_down(at, button, Modifiers::default());
                    cx.simulate_mouse_up(at, button, Modifiers::default());
                    cx.run_until_parked();
                    // Whatever opened is clicked too, then put away.
                    if row % 6 == 5 {
                        cx.simulate_keystrokes("escape escape");
                        show(cx);
                    }
                }
            }
        }
    };
    let go = |to: Destination| {
        move |cx: &mut VisualTestContext| {
            cx.update(|window, cx| shell::navigate(to.clone(), false, window, cx));
            cx.run_until_parked();
        }
    };
    for to in [
        Destination::Clusters,
        Destination::List(ListKey::Workloads),
        Destination::List(ListKey::kind("", "events")),
    ] {
        let show = go(to);
        show(cx);
        settle(cx);
        sweep("list", cx, &show);
    }
    for tab in ["Overview", "YAML", "Events", "Logs", "Shell"] {
        let show = move |cx: &mut VisualTestContext| {
            let view = cx.update(|window, cx| shell::open_object(checkout(), window, cx));
            cx.update(|window, cx| show_tab(&view.unwrap(), tab, window, cx));
            cx.run_until_parked();
        };
        show(cx);
        settle(cx);
        sweep(tab, cx, &show);
    }
}

fn active_object(cx: &mut VisualTestContext) -> ObjectRef {
    cx.update(|_, cx| {
        let item = shell::workspace(cx).read(cx).active_item(cx).unwrap();
        let view = item.view().downcast::<ObjectView>().unwrap();
        view.read(cx).object().clone()
    })
}

#[gpui::test]
async fn a_cronjob_runs_now_in_a_job_of_its_own(cx: &mut TestAppContext) {
    let (_, services, cx) = start(cx);
    let cronjob = ObjectRef {
        context: ContextId::from("gke-prod-us-east1"),
        kind: KindId::new("batch", "v1", "cronjobs"),
        kind_name: "CronJob".into(),
        namespace: "data".into(),
        name: "nightly-report".into(),
    };
    let view = open(cronjob, "Overview", cx);
    cx.update(|window, cx| view.update(cx, |view, cx| view.trigger(window, cx)));
    settle(cx);

    let job = active_object(cx);
    assert_eq!(
        job.kind,
        KindId::new("batch", "v1", "jobs"),
        "the Job is opened"
    );
    assert!(job.name.starts_with("nightly-report-manual-"), "{job:?}");
    assert_eq!(&*job.namespace, "data");
    let answer = services.request(Request::GetObject { object: job }).await;
    assert!(matches!(answer, Ok(Response::Object(_))), "{answer:?}");
}

/// The demo backend, except that usage waits until it is let through.
struct Held {
    demo: Arc<DemoServices>,
    waiting: Arc<Mutex<Vec<futures::channel::oneshot::Sender<()>>>>,
}

impl Services for Held {
    fn request(&self, request: Request) -> BoxFuture<'static, Result<Response, ServiceError>> {
        self.demo.request(request)
    }

    fn subscribe(&self, topic: Topic) -> EventStream {
        use futures::StreamExt as _;
        if !matches!(topic, Topic::Metrics { .. }) {
            return self.demo.subscribe(topic);
        }
        let (go, wait) = futures::channel::oneshot::channel();
        self.waiting.lock().unwrap().push(go);
        let demo = self.demo.clone();
        futures::stream::once(wait)
            .flat_map(move |_| demo.subscribe(topic.clone()))
            .boxed()
    }
}

#[gpui::test]
fn charts_hold_their_place_while_usage_is_read(cx: &mut TestAppContext) {
    let waiting = Arc::<Mutex<Vec<_>>>::default();
    let services = Arc::new(Held {
        demo: Arc::new(DemoServices::new(cx.executor(), false)),
        waiting: waiting.clone(),
    });
    cx.update(|cx| shell::init(services, Rc::new(TestHost), cx));
    let (_, cx) = cx.add_window_view(Shell::new);
    cx.simulate_resize(size(px(1600.), px(1000.)));
    settle(cx);
    let let_through = |cx: &mut VisualTestContext| {
        for go in waiting.lock().unwrap().drain(..) {
            go.send(()).ok();
        }
        settle(cx);
    };
    let view = open(checkout(), "Overview", cx);
    let charts = view.read_with(cx, |view, _| view.charts()).expect("charts");

    let placeholder = cx
        .debug_bounds("CPU placeholder")
        .expect("an empty chart while usage is read");
    assert!(charts.read_with(cx, |charts, _| charts.loading()));
    assert!(cx.debug_bounds("CPU plot").is_none());

    let_through(cx);
    let chart = cx
        .debug_bounds("CPU chart")
        .expect("the chart, once usage comes");
    assert!(cx.debug_bounds("CPU placeholder").is_none());
    assert!(!charts.read_with(cx, |charts, _| charts.loading()));
    // Nothing below it moves.
    assert_eq!(chart.origin, placeholder.origin);
    assert!(
        (chart.size.height - placeholder.size.height).abs() < px(1.),
        "{chart:?} {placeholder:?}"
    );

    // Another range: what was there stays until it comes.
    charts.update(cx, |charts, cx| charts.show_range(86_400, cx));
    settle(cx);
    assert!(charts.read_with(cx, |charts, _| charts.loading()));
    assert!(cx.debug_bounds("CPU plot").is_some());
    let first = |charts: &Entity<UsageCharts>, cx: &mut VisualTestContext| {
        charts.read_with(cx, |charts, _| charts.shown().1.unwrap().samples[0].time)
    };
    assert!(
        crate::time::now() - first(&charts, cx) <= 3600 + 60,
        "still the hour"
    );
    let_through(cx);
    assert!(!charts.read_with(cx, |charts, _| charts.loading()));
    assert!(
        crate::time::now() - first(&charts, cx) > 23 * 3600,
        "now the day"
    );
}

#[gpui::test]
fn charts_show_the_limits_of_the_time_pointed_at(cx: &mut TestAppContext) {
    let (_, _, cx) = start(cx);
    cx.simulate_resize(size(px(1600.), px(1000.)));
    let view = open(checkout(), "Overview", cx);
    let charts = view.read_with(cx, |view, _| view.charts()).expect("charts");
    settle(cx);
    let limit = charts.read_with(cx, |charts, _| {
        charts.shown().1.and_then(|metrics| metrics.cpu_limit)
    });
    let limit = limit.expect("checkout has a CPU limit");
    let legend = |amount: f64| -> &'static str {
        Box::leak(format!("CPU Limit {}", amount_text(amount, Metric::Cpu)).into_boxed_str())
    };
    assert!(cx.debug_bounds(legend(limit)).is_some(), "the limit now");

    // The demo raised the limits 25 minutes into the hour shown, from half of what they are.
    let plot = cx.debug_bounds("CPU plot").expect("the chart is on screen");
    let early = plot.origin + point(plot.size.width * 0.05, plot.size.height / 2.);
    cx.simulate_mouse_move(early, None, Modifiers::default());
    settle(cx);
    assert!(
        cx.debug_bounds(legend(limit / 2.)).is_some(),
        "the limit then"
    );
    let late = plot.origin + point(plot.size.width * 0.95, plot.size.height / 2.);
    cx.simulate_mouse_move(late, None, Modifiers::default());
    settle(cx);
    assert!(cx.debug_bounds(legend(limit)).is_some(), "and now again");
}

#[gpui::test]
async fn usage_reaches_back_as_far_as_prometheus_remembers(cx: &mut TestAppContext) {
    let (_, _, cx) = start(cx);
    let charts = |cx: &mut VisualTestContext| {
        let view = open(checkout(), "Overview", cx);
        view.read_with(cx, |view, _| view.charts()).expect("charts")
    };
    let first_and_range = |charts: &Entity<UsageCharts>, cx: &mut VisualTestContext| {
        charts.read_with(cx, |charts, _| {
            let (range, metrics) = charts.shown();
            let metrics = metrics.expect("usage");
            let first = metrics.samples.first().map(|sample| sample.time);
            (range, first, metrics.source.clone())
        })
    };

    let from_prometheus = charts(cx);
    let (range, first, source) = first_and_range(&from_prometheus, cx);
    assert_eq!(
        source.as_deref(),
        Some("Google Cloud Monitoring"),
        "checkout runs in a GKE cluster"
    );
    assert_eq!(range, 3600);
    let now = crate::time::now();
    assert!(
        first.is_some_and(|first| now - first <= 3600 + 15),
        "{first:?}"
    );

    from_prometheus.update(cx, |charts, cx| charts.show_range(7 * 86_400, cx));
    settle(cx);
    let (range, first, _) = first_and_range(&from_prometheus, cx);
    assert_eq!(range, 7 * 86_400);
    assert!(
        first.is_some_and(|first| now - first > 6 * 86_400),
        "a week is asked for: {first:?}"
    );

    // Turned off, usage is only what was recorded, which reaches back six hours at most. The
    // setting is read when usage is next asked for.
    cx.update(|_, cx| {
        let settings = AppState::get(cx).settings.clone();
        settings.update(cx, |settings, cx| {
            settings.update(cx, |settings| {
                let context = settings
                    .contexts
                    .iter_mut()
                    .find(|context| context.id == checkout().context)
                    .expect("the context is listed");
                context.prometheus = Some("off".into());
            })
        })
    });
    from_prometheus.update(cx, |charts, cx| charts.show_range(86_400, cx));
    settle(cx);
    let (range, _, source) = first_and_range(&from_prometheus, cx);
    assert_eq!(source, None);
    assert_eq!(range, 6 * 3600, "no further back than was recorded");
}

#[gpui::test]
async fn draining_a_node_moves_its_pods_but_not_its_daemons(cx: &mut TestAppContext) {
    let (_, services, cx) = start(cx);
    let pods = cx.update(|_, cx| {
        AppState::get(cx)
            .resources
            .clone()
            .update(cx, |resources, cx| {
                resources.list(&ListKey::kind("", "pods"), cx)
            })
    });
    settle(cx);
    let rows = |cx: &mut VisualTestContext| {
        pods.read_with(cx, |pods, _| {
            let entries = pods.entries();
            entries
                .iter()
                .map(|entry| entry.row.clone())
                .collect::<Vec<_>>()
        })
    };
    let before = rows(cx);
    let daemon = |name: &str| name.starts_with("node-exporter") || name.starts_with("kube-proxy");
    let busy = before
        .iter()
        .find(|row| !daemon(&row.object.name))
        .expect("a pod that has to move");
    let (context, node_name) = (busy.object.context.clone(), busy.cells[1].clone());
    let on_node = |rows: &[Arc<services_api::Row>]| {
        rows.iter()
            .filter(|row| row.object.context == context && row.cells[1] == node_name)
            .map(|row| row.object.name.to_string())
            .collect::<Vec<_>>()
    };
    let staying: Vec<_> = on_node(&before)
        .into_iter()
        .filter(|name| daemon(name))
        .collect();
    assert!(!staying.is_empty(), "the node runs a DaemonSet's pod");
    let node = ObjectRef {
        context: context.clone(),
        kind: KindId::new("", "v1", "nodes"),
        kind_name: "Node".into(),
        namespace: "".into(),
        name: node_name.as_str().into(),
    };

    let view = open(node.clone(), "Overview", cx);
    view.update(cx, |view, cx| view.drain(cx));
    settle(cx);

    let after = rows(cx);
    assert_eq!(
        on_node(&after),
        staying,
        "only the DaemonSets' pods are left"
    );
    assert_eq!(after.len(), before.len(), "the rest run elsewhere");
    match services.request(Request::GetObject { object: node }).await {
        Ok(Response::Object(detail)) => assert_eq!(detail.unschedulable, Some(true)),
        other => panic!("unexpected answer: {other:?}"),
    }
}

#[gpui::test]
fn logs_are_saved_as_they_are_shown(cx: &mut TestAppContext) {
    let (_, _, cx) = start(cx);
    let view = open(checkout(), "Logs", cx);
    let logs = view.read_with(cx, |view, _| view.logs().unwrap());
    let everything = logs.read_with(cx, |logs, _| logs.text_to_save());
    assert!(everything.lines().count() > 100);
    assert!(
        !everything.contains('\x1b'),
        "colours are left out of the file"
    );

    logs.update(cx, |logs, _| logs.filter_lines("level=error"));
    logs.update(cx, |logs, cx| logs.save(cx));
    cx.run_until_parked();
    assert!(cx.did_prompt_for_new_path(), "the save dialog is open");
    let path = std::env::temp_dir().join(format!("kubeslop-logs-{}.log", std::process::id()));
    cx.simulate_new_path_selection(|_| Some(path.clone()));
    settle(cx);

    let saved = std::fs::read_to_string(&path).unwrap();
    std::fs::remove_file(&path).ok();
    assert_eq!(saved, logs.read_with(cx, |logs, _| logs.text_to_save()));
    assert!(saved.lines().count() > 5, "{saved}");
    for line in saved.lines() {
        let (pod, text) = line.split_once(' ').unwrap();
        assert!(
            pod.starts_with("checkout-"),
            "a workload's lines name their pod: {line}"
        );
        assert!(
            text.starts_with("level=error"),
            "only what the filter lets through: {line}"
        );
    }
    let saved_note = cx.update(|_, cx| {
        let notifications = AppState::get(cx).notifications.read(cx);
        let newest = notifications.items().first().unwrap();
        (newest.title.to_string(), newest.body.to_string())
    });
    let lines = saved.lines().count();
    assert_eq!(
        saved_note,
        (format!("Saved {lines} lines"), path.display().to_string())
    );
}

/// The demo backend, with an extension that adds a tab to Deployments.
struct Extended {
    demo: DemoServices,
    sent: Arc<Mutex<Vec<serde_json::Value>>>,
}

impl Services for Extended {
    fn request(&self, request: Request) -> BoxFuture<'static, Result<Response, ServiceError>> {
        use services_api::{ActionResult, CallAnswer, CallKind, Field, FieldKind, Tone, UiNode};
        let Request::Extension(call) = request else {
            return self.demo.request(request);
        };
        let answer = match call.kind {
            CallKind::Render { view, .. } => {
                assert_eq!(view, "greeting");
                assert_eq!(
                    call.object.map(|object| object.name.to_string()).as_deref(),
                    Some("checkout")
                );
                CallAnswer::View(UiNode::Stack(vec![
                    UiNode::text("Hello from an extension"),
                    UiNode::Form {
                        fields: vec![Field {
                            id: "name".into(),
                            label: "Name".into(),
                            kind: FieldKind::Text {
                                value: "world".into(),
                                placeholder: String::new(),
                            },
                        }],
                        buttons: vec![
                            services_api::Button::new("Greet", "greet")
                                .input(serde_json::json!({ "loud": true })),
                        ],
                    },
                ]))
            }
            CallKind::Invoke { action, input } => {
                assert_eq!(action, "greet");
                self.sent.lock().unwrap().push(input);
                CallAnswer::Done(ActionResult::said(Tone::Good, "Greeted"))
            }
        };
        Box::pin(async move { Ok(Response::Extension(Box::new(answer))) })
    }

    fn subscribe(&self, topic: Topic) -> EventStream {
        use services_api::{Contribution, Event, ExtensionInfo, KindMatch, ObjectTab};
        let Topic::Extensions = topic else {
            return self.demo.subscribe(topic);
        };
        let info = ExtensionInfo {
            id: "nz.example.greeter".into(),
            name: "Greeter".into(),
            version: "1.0.0".into(),
            contributions: vec![Contribution::ObjectTab(ObjectTab {
                kind: KindMatch {
                    group: "apps".into(),
                    plural: "deployments".into(),
                },
                title: "Greeting".into(),
                view: "greeting".into(),
            })],
        };
        use futures::StreamExt as _;
        Box::pin(
            futures::stream::iter([Event::Extensions(vec![info])])
                .chain(futures::stream::pending()),
        )
    }
}

#[gpui::test]
fn extensions_add_tabs_whose_forms_send_what_was_typed(cx: &mut TestAppContext) {
    let sent = Arc::<Mutex<Vec<serde_json::Value>>>::default();
    let services = Arc::new(Extended {
        demo: DemoServices::new(cx.executor(), false),
        sent: sent.clone(),
    });
    cx.update(|cx| shell::init(services, Rc::new(TestHost), cx));
    let (_, cx) = cx.add_window_view(Shell::new);
    settle(cx);
    let view = open(checkout(), "Greeting", cx);
    assert!(cx.debug_bounds("page tab Greeting").is_some());
    let extension = cx
        .update(|_, cx| view.read(cx).extension_views())
        .pop()
        .expect("the tab is open");
    cx.update(|_, cx| {
        assert!(matches!(
            extension.read(cx).tree(),
            Some(services_api::UiNode::Stack(_))
        ));
    });
    let name = cx
        .update(|_, cx| extension.read(cx).field_editor("name"))
        .expect("a text field");
    name.update(cx, |name, cx| name.set_text("kubeslop", cx));
    extension.update(cx, |extension, cx| extension.press("Greet", cx));
    settle(cx);
    assert_eq!(
        *sent.lock().unwrap(),
        [serde_json::json!({ "loud": true, "name": "kubeslop" })]
    );
    let said = cx.update(|_, cx| {
        AppState::get(cx)
            .notifications
            .read(cx)
            .items()
            .iter()
            .any(|item| &*item.body == "Greeted")
    });
    assert!(said, "the extension's answer is a notification");
}

fn extensions_page(
    cx: &mut VisualTestContext,
) -> Entity<crate::views::extensions_page::ExtensionsPage> {
    cx.update(|window, cx| shell::navigate(Destination::Extensions, true, window, cx));
    settle(cx);
    cx.update(|_, cx| {
        let item = shell::workspace(cx).read(cx).active_item(cx).unwrap();
        item.view().downcast().unwrap()
    })
}

#[gpui::test]
fn extensions_are_installed_from_the_store_page(cx: &mut TestAppContext) {
    let (_, _, cx) = start(cx);
    let page = extensions_page(cx);
    // It opens on what's installed: Helm, built in, and not what the store offers.
    assert_eq!(
        cx.update(|_, cx| page.read(cx).tab()),
        crate::views::extensions_page::Tab::Installed
    );
    assert!(
        cx.debug_bounds("extension nz.laspruca.kubeslop.helm")
            .is_some()
    );
    assert!(
        cx.debug_bounds("extension nz.laspruca.kubeslop.argocd")
            .is_none()
    );
    let tab = cx.debug_bounds("page tab Marketplace").unwrap();
    cx.simulate_click(tab.center(), Modifiers::default());
    settle(cx);
    assert!(
        cx.debug_bounds("extension nz.laspruca.kubeslop.argocd")
            .is_some()
    );
    assert!(
        cx.debug_bounds("extension nz.laspruca.kubeslop.helm")
            .is_none()
    );
    let argocd = cx.update(|_, cx| {
        let listings = page.read(cx).listings();
        // Helm, built in, and the store's two.
        assert_eq!(listings.len(), 3);
        assert!(listings[0].is_built_in() && listings[0].installed.is_some());
        listings
            .iter()
            .find(|listing| listing.entry.name == "Argo CD")
            .cloned()
            .unwrap()
    });
    assert_eq!(argocd.installed, None);
    page.update_in(cx, |page, window, cx| page.install(&argocd, window, cx));
    settle(cx);
    let installed = cx.update(|_, cx| {
        page.read(cx)
            .listings()
            .iter()
            .find(|listing| listing.entry.name == "Argo CD")
            .and_then(|listing| listing.installed.clone())
    });
    assert_eq!(installed.as_deref(), Some("0.1.0"));
    // Once installed it's under Installed, not in the Marketplace.
    assert!(
        cx.debug_bounds("extension nz.laspruca.kubeslop.argocd")
            .is_none()
    );
    page.update(cx, |page, cx| {
        page.set_tab(crate::views::extensions_page::Tab::Installed, cx)
    });
    settle(cx);
    assert!(
        cx.debug_bounds("extension nz.laspruca.kubeslop.argocd")
            .is_some()
    );
}

#[gpui::test]
fn extensions_are_searched_in_the_tab_shown(cx: &mut TestAppContext) {
    let (_, _, cx) = start(cx);
    let page = extensions_page(cx);
    page.update(cx, |page, cx| {
        page.set_tab(crate::views::extensions_page::Tab::Marketplace, cx)
    });
    let search = cx.update(|_, cx| page.read(cx).search_field());
    search.update(cx, |search, cx| search.set_text("gitops", cx));
    settle(cx);
    assert!(
        cx.debug_bounds("extension nz.laspruca.kubeslop.argocd")
            .is_some()
    );
    assert!(
        cx.debug_bounds("extension nz.laspruca.kubeslop.certificates")
            .is_none()
    );
}

/// The demo backend, as a server is: it installs only what its values list.
struct Server {
    demo: DemoServices,
}

impl Services for Server {
    fn request(&self, request: Request) -> BoxFuture<'static, Result<Response, ServiceError>> {
        match request {
            Request::InstallExtension { store, id, version } => {
                let snippet = services_api::store::values_snippet(&id, &version, &store);
                Box::pin(async move {
                    Ok(Response::Installed(
                        services_api::store::Installed::AddToValues(snippet),
                    ))
                })
            }
            request => self.demo.request(request),
        }
    }

    fn subscribe(&self, topic: Topic) -> EventStream {
        self.demo.subscribe(topic)
    }
}

#[gpui::test]
fn a_server_says_what_to_add_to_its_values(cx: &mut TestAppContext) {
    let services = Arc::new(Server {
        demo: DemoServices::new(cx.executor(), false),
    });
    cx.update(|cx| shell::init(services, Rc::new(TestHost), cx));
    let (_, cx) = cx.add_window_view(Shell::new);
    settle(cx);
    let page = extensions_page(cx);
    let argocd = cx.update(|_, cx| {
        page.read(cx)
            .listings()
            .iter()
            .find(|listing| listing.entry.id == "nz.laspruca.kubeslop.argocd")
            .cloned()
            .unwrap()
    });
    page.update_in(cx, |page, window, cx| page.install(&argocd, window, cx));
    settle(cx);
    let snippet = cx
        .update(|_, cx| page.read(cx).snippet(cx))
        .expect("a snippet");
    assert!(
        snippet.contains("- id: nz.laspruca.kubeslop.argocd\n    version: 0.1.0"),
        "{snippet}"
    );
}
