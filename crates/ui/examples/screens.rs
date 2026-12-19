//! Draws the main screens to PNG files without opening a window:
//! `cargo run -p ui --example screens -- <directory>`
//!
//! With `--readme`, draws the README's screenshots, dark and 2000 pixels wide:
//! `cargo run -p ui --example screens -- --readme assets/screenshots`
//!
//! The README's are kept as 256-colour PNGs (`pngquant` or Pillow's `quantize`), a third the size.

use std::{path::PathBuf, rc::Rc, sync::Arc, time::Duration};

use gpui::{AnyWindowHandle, App, AppContext as _, Entity, HeadlessAppContext, Window, px, size};
use image::imageops::FilterType;
use services_api::{ContextId, KindId, ObjectRef};
use ui::{
    demo::DemoServices,
    shell::{self, Shell},
    stores::{
        AppState,
        resources::{ListKey, ResourceList},
        settings::Host,
    },
    views::resource_table,
};

struct DemoHost {
    dark: bool,
}

impl Host for DemoHost {
    fn load_settings(&self) -> Option<String> {
        if !self.dark {
            return Some(ui::demo::SETTINGS.into());
        }
        let mut settings: serde_json::Value = serde_json::from_str(ui::demo::SETTINGS).ok()?;
        settings["theme"] = "dark".into();
        Some(settings.to_string())
    }

    fn save_settings(&self, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

struct Screens {
    cx: HeadlessAppContext,
    window: AnyWindowHandle,
    directory: PathBuf,
    pods: Option<Entity<ResourceList>>,
    /// How wide to scale what is drawn down to, if at all.
    width: Option<u32>,
}

impl Screens {
    fn act(&mut self, action: impl FnOnce(&mut Window, &mut App)) -> anyhow::Result<()> {
        self.cx
            .update_window(self.window, |_, window, cx| action(window, cx))?;
        self.settle(5);
        Ok(())
    }

    fn show_tab(&mut self, object: ObjectRef, tab: &str) -> anyhow::Result<()> {
        self.act(|window, cx| {
            if let Some(view) = shell::open_object(object, window, cx) {
                ui::views::object_view::show_tab(&view, tab, window, cx);
            }
        })
    }

    fn first_pod(&mut self, app: &str) -> anyhow::Result<ObjectRef> {
        self.cx.update(|cx| {
            let list = AppState::get(cx)
                .resources
                .clone()
                .update(cx, |resources, cx| {
                    resources.list(&ListKey::kind("", "pods"), cx)
                });
            self.pods = Some(list);
        });
        self.settle(3);
        let pods = self.pods.clone();
        self.cx
            .update(|cx| {
                pods?
                    .read(cx)
                    .entries()
                    .into_iter()
                    .map(|entry| entry.row.object.clone())
                    .find(|object| object.name.starts_with(app))
            })
            .ok_or_else(|| anyhow::anyhow!("no pod of {app}"))
    }

    fn settle(&mut self, seconds: u64) {
        for _ in 0..seconds * 10 {
            self.cx.advance_clock(Duration::from_millis(100));
            self.cx.run_until_parked();
        }
    }

    fn save(&mut self, name: &str) -> anyhow::Result<()> {
        self.cx
            .update_window(self.window, |_, window, _| window.refresh())?;
        self.cx.run_until_parked();
        let mut image = self.cx.capture_screenshot(self.window)?;
        if let Some(width) = self.width {
            let height = image.height() * width / image.width();
            image = image::imageops::resize(&image, width, height, FilterType::Lanczos3);
        }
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

/// The demo in a window, drawn into `directory`.
fn start(directory: PathBuf, dark: bool, scaled_to: Option<u32>) -> anyhow::Result<Screens> {
    std::fs::create_dir_all(&directory)?;
    let mut cx = HeadlessAppContext::with_platform(
        gpui_platform::bench_text_system(),
        Arc::new(ui::assets::Assets),
        gpui_platform::current_headless_renderer,
    );
    cx.update(|cx| {
        let services = DemoServices::new(cx.background_executor().clone(), false);
        shell::init(Arc::new(services), Rc::new(DemoHost { dark }), cx);
    });
    let window = cx.open_window(size(px(1360.), px(860.)), |window, cx| {
        cx.new(|cx| Shell::new(window, cx))
    })?;
    let mut screens = Screens {
        cx,
        window: window.into(),
        directory,
        pods: None,
        width: scaled_to,
    };
    screens.settle(5);
    Ok(screens)
}

/// What the README shows, under the names it uses: dark, and 2000 pixels wide.
fn readme(directory: PathBuf) -> anyhow::Result<()> {
    let mut screens = start(directory, true, Some(2000))?;
    let checkout = object("deployments", "apps", "Deployment", "checkout");
    screens.save("workloads")?;
    screens.show_tab(checkout.clone(), "Overview")?;
    screens.save("deployment")?;
    screens.show_tab(checkout.clone(), "YAML")?;
    screens.save("yaml")?;
    screens.show_tab(checkout, "Logs")?;
    let pod = screens.first_pod("checkout")?;
    screens.show_tab(pod, "Shell")?;
    screens.act(|window, cx| window.dispatch_action(Box::new(ui::workspace::SplitRight), cx))?;
    screens.save("logs-and-shell")
}

fn main() -> anyhow::Result<()> {
    let mut arguments = std::env::args().skip(1).peekable();
    if arguments.next_if_eq("--readme").is_some() {
        let directory = arguments
            .next()
            .unwrap_or_else(|| "assets/screenshots".into());
        return readme(PathBuf::from(directory));
    }
    let directory = PathBuf::from(arguments.next().unwrap_or_else(|| ".".into()));
    let mut screens = start(directory, false, None)?;
    screens.save("workloads")?;

    screens.act(|window, cx| shell::open_list(ListKey::kind("", "pods"), None, window, cx))?;
    screens.save("pods")?;
    screens.act(|window, cx| shell::navigate(ui::nav::Destination::Clusters, false, window, cx))?;
    screens.save("clusters")?;

    screens.act(|window, cx| {
        shell::open_object(
            object("deployments", "apps", "Deployment", "checkout"),
            window,
            cx,
        );
    })?;
    screens.save("object")?;
    for tab in ["YAML", "Events", "Logs"] {
        screens.show_tab(object("deployments", "apps", "Deployment", "checkout"), tab)?;
        screens.save(&format!("object-{}", tab.to_lowercase()))?;
    }
    let config = object("configmaps", "", "ConfigMap", "checkout-config");
    screens.show_tab(config.clone(), "Data")?;
    screens.save("object-data")?;
    screens.act(|window, cx| {
        let data = shell::open_object(config, window, cx).and_then(|view| view.read(cx).data());
        if let Some(data) = data {
            data.update(cx, |data, cx| data.select_key("entrypoint.sh", window, cx));
        }
    })?;
    screens.save("object-data-shell")?;
    let pod = screens.first_pod("checkout")?;
    screens.show_tab(pod, "Shell")?;
    screens.save("object-shell")?;
    screens.act(|window, cx| window.dispatch_action(Box::new(ui::workspace::SplitRight), cx))?;
    screens.save("split")?;

    screens.act(|window, cx| shell::open_list(ListKey::kind("", "pods"), None, window, cx))?;
    for _ in 0..4 {
        screens.act(|window, cx| window.dispatch_action(Box::new(resource_table::MarkNext), cx))?;
    }
    screens.save("selection")?;
    screens.act(|window, cx| window.dispatch_action(Box::new(resource_table::DeleteMarked), cx))?;
    screens.save("selection-delete")?;
    screens.act(|window, cx| window.dispatch_action(Box::new(shell::OpenPalette), cx))?;
    screens.save("palette")?;

    screens.cx.update(|cx| {
        let contexts = AppState::get(cx).contexts.clone();
        contexts.update(cx, |contexts, cx| contexts.select_all(false, cx));
    });
    Ok(())
}
