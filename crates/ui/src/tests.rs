//! The whole interface against the made-up clusters, driven the way a person would.

use std::{rc::Rc, sync::Arc, time::Duration};

use editor::Editor;
use gpui::{
    Entity, EntityInputHandler as _, Modifiers, MouseButton, TestAppContext, VisualTestContext,
    point,
};
use services_api::{ContextId, KindId, ObjectRef, Request, Response, ServicesHandle};

use crate::{
    demo::DemoServices,
    nav::Destination,
    shell::{self, Shell},
    stores::{AppState, resources::ListKey, settings::Host},
    views::object_view::{ObjectView, show_tab},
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
