//! Installing from the interface, on the desktop: what is installed is kept in a file beside
//! the settings, and packages in a folder beside that.

use std::{
    path::PathBuf,
    sync::{Arc, Weak},
};

use futures::{FutureExt as _, future::BoxFuture};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use services::{Extensions, Loaded, extensions::Manager, wasm::Limits};
use services_api::{
    ErrorKind, ServiceError,
    store::{Installed, Listing},
};
use tokio::sync::Mutex;

use crate::{Cache, Stores, load};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Install {
    pub store: String,
    pub id: String,
    pub version: String,
    #[serde(default)]
    pub config: Value,
}

pub struct Installer {
    me: Weak<Self>,
    stores: Arc<Stores>,
    cache: Cache,
    extensions: Extensions,
    /// Loaded whatever is installed, unless an install has the same id.
    built_in: Vec<Loaded>,
    file: PathBuf,
    installed: Mutex<Vec<Install>>,
}

impl Installer {
    /// Keeps `extensions` up to date with what is installed. What was installed before is
    /// loaded by [`apply`](Self::apply), which may take a while: it may pull packages.
    pub fn new(
        stores: Arc<Stores>,
        cache: PathBuf,
        file: PathBuf,
        extensions: Extensions,
        built_in: Vec<Loaded>,
    ) -> Arc<Self> {
        let installed = std::fs::read(&file)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let installer = Arc::new_cyclic(|me| Self {
            me: me.clone(),
            stores,
            cache: Cache::new(cache),
            extensions,
            built_in,
            file,
            installed: Mutex::new(installed),
        });
        installer.extensions.set(installer.built_in.clone());
        installer
    }

    /// Loads everything installed, leaving out what fails, and says so.
    pub async fn apply(&self) {
        let installs = self.installed.lock().await.clone();
        let mut loaded = Vec::new();
        for install in &installs {
            match self.load(install).await {
                Ok(extension) => loaded.push(extension),
                Err(error) => log::warn!(
                    "can't load {} {}: {}",
                    install.id,
                    install.version,
                    error.message
                ),
            }
        }
        self.extensions
            .set(services::extensions::merge(self.built_in.clone(), loaded));
    }

    async fn load(&self, install: &Install) -> Result<Loaded, ServiceError> {
        let (entry, version) = self
            .stores
            .find(&install.store, &install.id, &install.version)
            .await?;
        let path = self.cache.ensure(&self.stores, &entry, &version).await?;
        load(&path, install.config.clone(), Limits::default()).await
    }

    async fn save(&self, installs: &[Install]) -> Result<(), ServiceError> {
        let text = serde_json::to_vec_pretty(installs).unwrap_or_default();
        if let Some(parent) = self.file.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(crate::io)?;
        }
        tokio::fs::write(&self.file, text).await.map_err(crate::io)
    }
}

/// Every store's listings, marking what is installed. A store that can't be read is left out,
/// unless none can.
pub(crate) async fn listings(
    stores: &Stores,
    installed: impl Fn(&str) -> Option<String>,
) -> Result<Vec<Listing>, ServiceError> {
    let mut listings = Vec::new();
    let mut failure = None;
    for source in stores.sources() {
        match stores.index(&source.name).await {
            Ok(index) => listings.extend(index.extensions.iter().map(|entry| Listing {
                store: source.name.clone(),
                installed: installed(&entry.id),
                entry: entry.clone(),
            })),
            Err(error) => {
                log::warn!("can't read the store {}: {}", source.name, error.message);
                failure = Some(error);
            }
        }
    }
    match (listings.is_empty(), failure) {
        (true, Some(error)) => Err(error),
        _ => Ok(listings),
    }
}

impl Manager for Installer {
    fn listings(&self) -> BoxFuture<'static, Result<Vec<Listing>, ServiceError>> {
        let (stores, extensions) = (self.stores.clone(), self.extensions.clone());
        async move {
            listings(&stores, |id| {
                extensions
                    .current()
                    .iter()
                    .find(|loaded| loaded.info.id == id && loaded.manifest.is_some())
                    .map(|loaded| loaded.info.version.clone())
            })
            .await
        }
        .boxed()
    }

    fn install(
        &self,
        store: String,
        id: String,
        version: String,
    ) -> BoxFuture<'static, Result<Installed, ServiceError>> {
        let install = Install {
            store,
            id,
            version,
            config: Value::Null,
        };
        self.install_now(install).boxed()
    }

    fn uninstall(&self, id: String) -> BoxFuture<'static, Result<(), ServiceError>> {
        self.uninstall_now(id).boxed()
    }

    fn installs(&self) -> bool {
        true
    }
}

impl Installer {
    fn shared(&self) -> Option<Arc<Self>> {
        self.me.upgrade()
    }

    fn install_now(
        &self,
        install: Install,
    ) -> impl Future<Output = Result<Installed, ServiceError>> + 'static {
        let shared = self.shared();
        async move {
            let this = shared.ok_or_else(gone)?;
            // Loaded first, so that one that fails isn't recorded.
            this.load(&install).await?;
            let installs = {
                let mut installed = this.installed.lock().await;
                let config = installed
                    .iter()
                    .find(|other| other.id == install.id)
                    .map_or(Value::Null, |other| other.config.clone());
                installed.retain(|other| other.id != install.id);
                installed.push(Install { config, ..install });
                installed.clone()
            };
            this.save(&installs).await?;
            this.apply().await;
            Ok(Installed::Loaded)
        }
    }

    fn uninstall_now(
        &self,
        id: String,
    ) -> impl Future<Output = Result<(), ServiceError>> + 'static {
        let shared = self.shared();
        async move {
            let this = shared.ok_or_else(gone)?;
            let installs = {
                let mut installed = this.installed.lock().await;
                let before = installed.len();
                installed.retain(|other| other.id != id);
                if installed.len() == before {
                    return Err(ServiceError::new(
                        ErrorKind::NotFound,
                        format!("{id} isn't installed"),
                    ));
                }
                installed.clone()
            };
            this.save(&installs).await?;
            this.apply().await;
            Ok(())
        }
    }
}

fn gone() -> ServiceError {
    ServiceError::new(ErrorKind::Other, "The installer has stopped")
}
