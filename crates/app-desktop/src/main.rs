#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! The whole application in one process: the interface calls the backend directly, so nothing
//! listens on a port.

#[cfg(unix)]
mod environment;

use std::{
    env, fs,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};

use anyhow::Context as _;
use futures::StreamExt as _;
use gpui::{App, Task};
use services::KubeServices;
use services_api::{ServiceError, ServicesHandle, Tone};
use ui::{
    demo::DemoServices,
    shell,
    stores::{
        AppState,
        settings::{Host, Settings},
    },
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
}

/// Where each system keeps the settings of its applications.
/// Installed extensions sit beside the settings.
fn extensions_path(settings: Option<&std::path::Path>) -> Option<PathBuf> {
    if let Some(path) = env::var_os("KUBESLOP_EXTENSIONS_DIR") {
        return Some(path.into());
    }
    Some(settings?.parent()?.join("extensions"))
}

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

/// Keeps the list of contexts up to date with the files it comes from.
fn follow_kubeconfigs(services: &KubeServices, cx: &mut App) {
    let mut changes = services.kubeconfig_changes();
    cx.spawn(async move |cx| {
        while let Some(read) = changes.next().await {
            cx.update(|cx| {
                let state = AppState::get(cx).clone();
                state
                    .contexts
                    .update(cx, |contexts, cx| contexts.reload(cx));
                if let Err(error) = read {
                    state.notifications.update(cx, |notifications, cx| {
                        let title = "Could not read your kubeconfig";
                        notifications.push(Tone::Error, title, error.message, cx)
                    });
                }
            });
        }
    })
    .detach();
}

fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    let demo = env::args().skip(1).any(|argument| argument == "--demo");
    #[cfg(unix)]
    if !demo {
        environment::load_from_login_shell();
    }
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
                let extensions = services::Extensions::default();
                // Helm, unless it is taken away. Everything else comes from the stores.
                let built_in = vec![services::Loaded::new(
                    services::Helm,
                    serde_json::Value::Null,
                )];
                let development = extensions_path(settings.as_deref())
                    .filter(|directory| directory.is_dir())
                    .map(|directory| services::wasm::load_directory(&directory, Default::default()))
                    .unwrap_or_default();
                let mut services = KubeServices::from_kubeconfig(files, handle.clone())
                    .with_extensions(extensions.clone());
                let stores = kubeslop_store::Stores::new(vec![
                    services_api::store::StoreSource::default_store(),
                ]);
                match (
                    stores,
                    settings.as_deref().and_then(std::path::Path::parent),
                ) {
                    (Ok(stores), Some(directory)) => {
                        // Installed from the interface: recorded beside the settings.
                        let installer = kubeslop_store::installer::Installer::new(
                            Arc::new(stores),
                            directory.join("extension-cache"),
                            directory.join("extensions.json"),
                            extensions,
                            built_in,
                            development,
                        );
                        handle.spawn({
                            let installer = installer.clone();
                            async move { installer.apply().await }
                        });
                        services = services.with_manager(installer);
                    }
                    (Err(error), _) => {
                        log::warn!("extension stores can't be used: {}", error.message);
                        extensions.set(services::extensions::merge(built_in, development));
                    }
                    (_, None) => {
                        extensions.set(services::extensions::merge(built_in, development))
                    }
                }
                (
                    Arc::new(services.clone()),
                    Desktop {
                        settings,
                        services: Some(services),
                    },
                )
            };
            // Before the interface first reads the files, so that no change falls in between.
            if let Some(services) = &desktop.services {
                follow_kubeconfigs(services, cx);
            }
            shell::init(services, Rc::new(desktop), cx);
            shell::run(cx);
        });
    runtime.shutdown_background();
    Ok(())
}
