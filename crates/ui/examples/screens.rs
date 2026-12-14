//! Draws the main screens to PNG files without opening a window:
//! `cargo run -p ui --example screens -- <directory>`

use std::{path::PathBuf, rc::Rc, sync::Arc, time::Duration};

use gpui::{AnyWindowHandle, App, AppContext as _, HeadlessAppContext, Window, px, size};
use services_api::{ContextId, KindId, ObjectRef};
use ui::{
    demo::DemoServices,
    shell::{self, Shell},
    stores::{AppState, resources::ListKey, settings::Host},
};

struct DemoHost;

impl Host for DemoHost {
    fn load_settings(&self) -> Option<String> {
        Some(include_str!("../src/demo_settings.json").into())
    }

    fn save_settings(&self, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

struct Screens {
    cx: HeadlessAppContext,
    window: AnyWindowHandle,
    directory: PathBuf,
}

impl Screens {
    fn act(&mut self, action: impl FnOnce(&mut Window, &mut App)) -> anyhow::Result<()> {
        self.cx.update_window(self.window, |_, window, cx| action(window, cx))?;
        self.settle(5);
        Ok(())
    }

    fn settle(&mut self, seconds: u64) {
        for _ in 0..seconds * 10 {
            self.cx.advance_clock(Duration::from_millis(100));
            self.cx.run_until_parked();
        }
    }

    fn save(&mut self, name: &str) -> anyhow::Result<()> {
        self.cx.update_window(self.window, |_, window, _| window.refresh())?;
        self.cx.run_until_parked();
        let image = self.cx.capture_screenshot(self.window)?;
        image.save(self.directory.join(format!("{name}.png")))?;
        Ok(())
    }
}

fn object(plural: &str, group: &str, kind: &str, name: &str) -> ObjectRef {
    ObjectRef {
        context: ContextId::from("gke-prod-us-east1"),
        kind: KindId::new(group, "v1", plural),
        kind_name: kind.into(),
        namespace: "shop".into(),
        name: name.into(),
    }
}

fn main() -> anyhow::Result<()> {
    let directory = PathBuf::from(std::env::args().nth(1).unwrap_or_else(|| ".".into()));
    std::fs::create_dir_all(&directory)?;
    let mut cx = HeadlessAppContext::with_platform(
        gpui_platform::bench_text_system(),
        Arc::new(ui::assets::Assets),
        gpui_platform::current_headless_renderer,
    );
    cx.update(|cx| {
        let services = DemoServices::new(cx.background_executor().clone(), false);
        shell::init(Arc::new(services), Rc::new(DemoHost), cx);
    });
    let window = cx.open_window(size(px(1360.), px(860.)), |window, cx| {
        cx.new(|cx| Shell::new(window, cx))
    })?;
    let mut screens = Screens { cx, window: window.into(), directory };
    screens.settle(5);
    screens.save("workloads")?;

    screens.act(|window, cx| shell::open_list(ListKey::kind("", "pods"), None, window, cx))?;
    screens.save("pods")?;
    screens.act(|window, cx| shell::navigate(ui::nav::Destination::Clusters, false, window, cx))?;
    screens.save("clusters")?;

    screens.act(|window, cx| {
        shell::open_object(object("deployments", "apps", "Deployment", "checkout"), window, cx)
    })?;
    screens.save("object")?;
    screens.act(|window, cx| window.dispatch_action(Box::new(ui::workspace::SplitRight), cx))?;
    screens.save("split")?;
    screens.act(|window, cx| window.dispatch_action(Box::new(shell::OpenPalette), cx))?;
    screens.save("palette")?;

    screens.cx.update(|cx| {
        let contexts = AppState::get(cx).contexts.clone();
        contexts.update(cx, |contexts, cx| contexts.select_all(false, cx));
    });
    Ok(())
}
