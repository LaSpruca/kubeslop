#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! The whole application in one process: the interface calls the backend directly, so nothing
//! listens on a port.

use std::{
    env, fs,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};

use anyhow::Context as _;
use gpui::{App, Task};
use services::KubeServices;
use services_api::{ServiceError, ServicesHandle};
use ui::{
    demo::DemoServices,
    shell,
    stores::settings::{Host, Settings},
};

struct Desktop {
    settings: Option<PathBuf>,
    services: Option<KubeServices>,
}

impl Host for Desktop {
    fn load_settings(&self) -> Option<String> {
        let path = self.settings.as_ref()?;
        match fs::read_to_string(path) {
            Ok(settings) => Some(settings),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                log::error!("reading {}: {error}", path.display());
                None
            }
        }
    }

    fn save_settings(&self, settings: &str) -> anyhow::Result<()> {
        let Some(path) = &self.settings else {
            return Ok(());
        };
        if let Some(directory) = path.parent() {
            fs::create_dir_all(directory)?;
        }
        // Write beside it and swap, so a crash can't leave half a file.
        let temporary = path.with_extension("json.tmp");
        fs::write(&temporary, settings).context("writing settings")?;
        fs::rename(&temporary, path).context("replacing settings")
    }

    fn add_kubeconfigs(
        &self,
        paths: Vec<PathBuf>,
        cx: &mut App,
    ) -> Option<Task<Result<(), ServiceError>>> {
        let services = self.services.clone()?;
        Some(
            cx.background_executor()
                .spawn(async move { services.add_kubeconfigs(paths) }),
        )
    }

    fn draws_title_bar(&self) -> bool {
        true
    }

    fn has_files(&self) -> bool {
        self.services.is_some()
    }

    fn prepare_window(&self, window: &mut gpui::Window) {
        #[cfg(target_os = "macos")]
        macos::draw_with_two_images(window);
        #[cfg(not(target_os = "macos"))]
        let _ = window;
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use objc2::{msg_send, runtime::AnyObject, sel};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    /// GPUI asks for three images the size of the window to draw into, which on a large
    /// display is over 100 MB. Two are plenty for a window that redraws when something changes:
    /// one on screen and one being drawn.
    pub fn draw_with_two_images(window: &gpui::Window) {
        let view = match HasWindowHandle::window_handle(window).map(|handle| handle.as_raw()) {
            Ok(RawWindowHandle::AppKit(handle)) => handle.ns_view.as_ptr().cast::<AnyObject>(),
            _ => return,
        };
        // SAFETY: The view is the window's own, alive while the window is. The layer is only
        // touched through selectors it is checked to answer.
        unsafe {
            let layer: *mut AnyObject = msg_send![view, layer];
            let Some(layer) = layer.as_ref() else {
                return log::warn!("the window has no layer to configure");
            };
            let answers: bool =
                msg_send![layer, respondsToSelector: sel!(setMaximumDrawableCount:)];
            if answers {
                let _: () = msg_send![layer, setMaximumDrawableCount: 2usize];
            }
        }
    }
}

/// Where each system keeps the settings of its applications.
fn settings_path() -> Option<PathBuf> {
    if let Some(path) = env::var_os("KUBESLOP_SETTINGS") {
        return Some(path.into());
    }
    let home = env::home_dir();
    let directory = if cfg!(target_os = "macos") {
        home?.join("Library/Application Support")
    } else if cfg!(windows) {
        env::var_os("APPDATA")?.into()
    } else {
        match env::var_os("XDG_CONFIG_HOME") {
            Some(directory) => directory.into(),
            None => home?.join(".config"),
        }
    };
    Some(directory.join("kubeslop/settings.json"))
}

/// The files kubectl would read, then the ones added in kubeslop.
fn kubeconfigs(settings: Option<&Path>) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = match env::var_os("KUBECONFIG").filter(|value| !value.is_empty())
    {
        Some(paths) => env::split_paths(&paths)
            .filter(|path| !path.as_os_str().is_empty())
            .collect(),
        None => env::home_dir()
            .map(|home| home.join(".kube/config"))
            .into_iter()
            .collect(),
    };
    let added = settings
        .and_then(|path| fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str::<Settings>(&text).ok())
        .map(|settings| settings.kubeconfigs)
        .unwrap_or_default();
    for path in added {
        if !files.contains(&path) {
            files.push(path);
        }
    }
    files
}

fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    let demo = env::args().skip(1).any(|argument| argument == "--demo");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("kubernetes")
        .enable_all()
        .build()
        .context("starting the Kubernetes backend")?;
    let handle = runtime.handle().clone();

    gpui_platform::application()
        .with_assets(ui::assets::Assets)
        .run(move |cx: &mut App| {
            let (services, desktop): (ServicesHandle, _) = if demo {
                let services = DemoServices::new(cx.background_executor().clone(), true);
                (
                    Arc::new(services),
                    Desktop {
                        settings: None,
                        services: None,
                    },
                )
            } else {
                let settings = settings_path();
                let files = kubeconfigs(settings.as_deref());
                let services = KubeServices::from_kubeconfig(files, handle);
                (
                    Arc::new(services.clone()),
                    Desktop {
                        settings,
                        services: Some(services),
                    },
                )
            };
            shell::init(services, Rc::new(desktop), cx);
            shell::run(cx);
        });
    runtime.shutdown_background();
    Ok(())
}
