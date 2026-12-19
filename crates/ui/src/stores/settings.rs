use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    rc::Rc,
};

use gpui::{App, Context, Task};
use serde::{Deserialize, Serialize};
use services_api::{ContextId, ServiceError};

/// What differs between running as an application and running in a page.
pub trait Host: 'static {
    fn load_settings(&self) -> Option<String>;
    fn save_settings(&self, settings: &str) -> anyhow::Result<()>;

    /// Whether the window leaves room for the operating system's own buttons.
    fn draws_title_bar(&self) -> bool {
        false
    }

    /// Adds kubeconfig files to the ones already read, where the host has files to read.
    fn add_kubeconfigs(
        &self,
        _paths: Vec<PathBuf>,
        _cx: &mut App,
    ) -> Option<Task<Result<(), ServiceError>>> {
        None
    }

    fn has_files(&self) -> bool {
        false
    }

    /// Asks where to keep `contents` and writes it there, answering with where it went, or
    /// `None` when the person changed their mind. `name` is the file name to suggest.
    fn save_file(
        &self,
        name: &str,
        contents: String,
        cx: &mut App,
    ) -> Task<anyhow::Result<Option<String>>> {
        let chosen = cx.prompt_for_new_path(&downloads(), Some(name));
        cx.spawn(async move |cx| {
            let Ok(chosen) = chosen.await else {
                return Ok(None);
            };
            let Some(path) = chosen? else {
                return Ok(None);
            };
            let write = async move {
                std::fs::write(&path, contents)?;
                Ok(Some(path.display().to_string()))
            };
            cx.background_executor().spawn(write).await
        })
    }
}

/// Where a saved file goes first: the Downloads folder, else the home folder.
fn downloads() -> PathBuf {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    let downloads = home.as_deref().map(|home| home.join("Downloads"));
    downloads
        .filter(|path| path.is_dir())
        .or(home)
        .unwrap_or_else(|| Path::new(".").to_path_buf())
}

/// Everything the user arranged. It lives apart from kubeconfig, which is only ever read.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub groups: Vec<Group>,
    /// In display order.
    pub contexts: Vec<ContextSettings>,
    /// Sidebar folders the user closed, and custom resource groups they opened.
    pub toggled_folders: BTreeSet<String>,
    pub sidebar_width: Option<f32>,
    /// The list of keys beside a ConfigMap's or Secret's values.
    pub data_keys_width: Option<f32>,
    pub contexts_height: Option<f32>,
    pub kubeconfigs: Vec<PathBuf>,
    /// For the pod a shell on a node is opened from, where the default can't be pulled.
    pub node_shell_image: Option<String>,
    pub theme: crate::theme::Appearance,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Group {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub icon: Option<GroupIcon>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum GroupIcon {
    Globe,
    Flask,
    Laptop,
    Cloud,
    Server,
    Database,
    Shield,
    Bolt,
    Folder,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextSettings {
    pub id: ContextId,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub group: Option<String>,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub connect_at_startup: bool,
    /// Where usage history comes from, as `namespace/service[:port]` for a Prometheus, or `off`
    /// to only record it while watching. Otherwise a GKE cluster's Cloud Monitoring is tried
    /// first, then Prometheus is looked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prometheus: Option<String>,
}

impl ContextSettings {
    pub fn new(id: ContextId) -> Self {
        Self {
            id,
            name: None,
            group: None,
            hidden: false,
            connect_at_startup: false,
            prometheus: None,
        }
    }
}

pub struct SettingsStore {
    host: Rc<dyn Host>,
    settings: Settings,
    /// Set when the stored settings couldn't be read, so they aren't overwritten with defaults.
    pub unreadable: Option<String>,
    save: Option<Task<()>>,
}

impl SettingsStore {
    pub fn load(host: Rc<dyn Host>) -> Self {
        let mut unreadable = None;
        let settings = host
            .load_settings()
            .and_then(|text| {
                serde_json::from_str(&text)
                    .inspect_err(|error| {
                        log::error!("could not read settings: {error}");
                        unreadable = Some(error.to_string());
                    })
                    .ok()
            })
            .unwrap_or_default();
        Self {
            host,
            settings,
            unreadable,
            save: None,
        }
    }

    pub fn get(&self) -> &Settings {
        &self.settings
    }

    pub fn update(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut Settings)) {
        let before = self.settings.clone();
        change(&mut self.settings);
        if self.settings == before {
            return;
        }
        cx.notify();
        if self.unreadable.is_some() {
            return;
        }
        // Dragging a divider changes settings on every frame, so wait for it to settle.
        self.save = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(400))
                .await;
            this.update(cx, |this, _| this.save_now()).ok();
        }));
    }

    pub fn save_now(&mut self) {
        self.save = None;
        let saved = serde_json::to_string_pretty(&self.settings)
            .map_err(anyhow::Error::from)
            .and_then(|text| self.host.save_settings(&text));
        if let Err(error) = saved {
            log::error!("could not save settings: {error:#}");
        }
    }

    pub fn has_unsaved_changes(&self) -> bool {
        self.save.is_some()
    }
}
