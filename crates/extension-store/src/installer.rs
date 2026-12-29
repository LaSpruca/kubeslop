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
    store::{BUILT_IN, Installed, Listing},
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

/// What `extensions.json` keeps.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Saved {
    pub installed: Vec<Install>,
    /// Built-in extensions taken away, by id.
    #[serde(default)]
    pub removed: Vec<String>,
}

/// The file as it is now, or as it was when it only listed installs.
#[derive(Deserialize)]
#[serde(untagged)]
enum OnDisk {
    Saved(Saved),
    Installs(Vec<Install>),
}

pub struct Installer {
    me: Weak<Self>,
    stores: Arc<Stores>,
    cache: Cache,
    extensions: Extensions,
    /// Loaded unless taken away, or an install has the same id.
    built_in: Vec<Loaded>,
    /// Loaded whatever is installed, such as those from a development directory.
    always: Vec<Loaded>,
    file: PathBuf,
    saved: Mutex<Saved>,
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
        always: Vec<Loaded>,
    ) -> Arc<Self> {
        let saved = std::fs::read(&file)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .map_or_else(Saved::default, |on_disk| match on_disk {
                OnDisk::Saved(saved) => saved,
                OnDisk::Installs(installed) => Saved {
                    installed,
                    removed: Vec::new(),
                },
            });
        let installer = Arc::new_cyclic(|me| Self {
            me: me.clone(),
            stores,
            cache: Cache::new(cache),
            extensions,
            built_in,
            always,
            file,
            saved: Mutex::new(saved.clone()),
        });
        installer.extensions.set(services::extensions::merge(
            installer.built_in_kept(&saved.removed),
            installer.always.clone(),
        ));
        installer
    }

    /// The built-in extensions, but those taken away.
    fn built_in_kept(&self, removed: &[String]) -> Vec<Loaded> {
        self.built_in
            .iter()
            .filter(|loaded| !removed.contains(&loaded.info.id))
            .cloned()
            .collect()
    }

    /// Loads everything installed, leaving out what fails, and says so.
    pub async fn apply(&self) {
        let saved = self.saved.lock().await.clone();
        let mut loaded = Vec::new();
        for install in &saved.installed {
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
        let loaded = services::extensions::merge(self.built_in_kept(&saved.removed), loaded);
        self.extensions
            .set(services::extensions::merge(loaded, self.always.clone()));
    }

    async fn load(&self, install: &Install) -> Result<Loaded, ServiceError> {
        let (entry, version) = self
            .stores
            .find(&install.store, &install.id, &install.version)
            .await?;
        let path = self.cache.ensure(&self.stores, &entry, &version).await?;
        load(&path, install.config.clone(), Limits::default()).await
    }

    async fn save(&self, saved: &Saved) -> Result<(), ServiceError> {
        let text = serde_json::to_vec_pretty(saved).unwrap_or_default();
        if let Some(parent) = self.file.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(crate::io)?;
        }
        tokio::fs::write(&self.file, text).await.map_err(crate::io)
    }
}

/// The extensions built in, marking those loaded.
pub(crate) fn built_in_listings(built_in: &[Loaded], extensions: &Extensions) -> Vec<Listing> {
    let current = extensions.current();
    built_in
        .iter()
        .map(|loaded| {
            let on = current
                .iter()
                .any(|other| other.info.id == loaded.info.id && other.manifest.is_none());
            Listing::built_in(&loaded.info, on)
        })
        .collect()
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
        let built_in = built_in_listings(&self.built_in, &extensions);
        async move {
            let stores = listings(&stores, |id| {
                extensions
                    .current()
                    .iter()
                    .find(|loaded| loaded.info.id == id && loaded.manifest.is_some())
                    .map(|loaded| loaded.info.version.clone())
            })
            .await;
            match (stores, built_in.is_empty()) {
                (Ok(listings), _) => Ok(built_in.into_iter().chain(listings).collect()),
                // Built-in ones can still be turned on and off without a store.
                (Err(error), false) => {
                    log::warn!("no store can be read: {}", error.message);
                    Ok(built_in)
                }
                (Err(error), true) => Err(error),
            }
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
            if install.store == BUILT_IN {
                if this.built_in.iter().all(|loaded| loaded.info.id != install.id) {
                    return Err(ServiceError::new(
                        ErrorKind::NotFound,
                        format!("{} isn't built in", install.id),
                    ));
                }
                let saved = {
                    let mut saved = this.saved.lock().await;
                    saved.removed.retain(|id| *id != install.id);
                    saved.clone()
                };
                this.save(&saved).await?;
                this.apply().await;
                return Ok(Installed::Loaded);
            }
            // Loaded first, so that one that fails isn't recorded.
            this.load(&install).await?;
            let saved = {
                let mut saved = this.saved.lock().await;
                let config = saved
                    .installed
                    .iter()
                    .find(|other| other.id == install.id)
                    .map_or(Value::Null, |other| other.config.clone());
                saved.installed.retain(|other| other.id != install.id);
                saved.installed.push(Install { config, ..install });
                saved.clone()
            };
            this.save(&saved).await?;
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
            let built_in = this.built_in.iter().any(|loaded| loaded.info.id == id);
            let saved = {
                let mut saved = this.saved.lock().await;
                let before = saved.installed.len();
                saved.installed.retain(|other| other.id != id);
                let taken_away = built_in && !saved.removed.contains(&id);
                if taken_away {
                    saved.removed.push(id.clone());
                }
                if saved.installed.len() == before && !taken_away {
                    return Err(ServiceError::new(
                        ErrorKind::NotFound,
                        format!("{id} isn't installed"),
                    ));
                }
                saved.clone()
            };
            this.save(&saved).await?;
            this.apply().await;
            Ok(())
        }
    }
}

fn gone() -> ServiceError {
    ServiceError::new(ErrorKind::Other, "The installer has stopped")
}

#[cfg(test)]
mod tests {
    use services::kubeslop_extension::{
        ActionResult, Error, Extension, ExtensionInfo, Host, Target, UiNode, unknown,
    };

    use super::*;

    struct Hello;

    impl Extension for Hello {
        fn info(&self) -> ExtensionInfo {
            ExtensionInfo {
                id: "nz.example.hello".into(),
                name: "Hello".into(),
                version: "1.0.0".into(),
                contributions: Vec::new(),
            }
        }

        fn render(&self, _: &dyn Host, _: &Target, view: &str, _: &Value) -> Result<UiNode, Error> {
            Err(unknown("view", view))
        }

        fn invoke(
            &self,
            _: &dyn Host,
            _: &Target,
            action: &str,
            _: &Value,
        ) -> Result<ActionResult, Error> {
            Err(unknown("action", action))
        }
    }

    fn installer(directory: &std::path::Path, extensions: &Extensions) -> Arc<Installer> {
        Installer::new(
            Arc::new(Stores::new(Vec::new()).unwrap()),
            directory.join("cache"),
            directory.join("extensions.json"),
            extensions.clone(),
            vec![Loaded::new(Hello, Value::Null)],
            Vec::new(),
        )
    }

    #[tokio::test]
    async fn built_in_extensions_are_taken_away_and_put_back() {
        let directory = tempfile::tempdir().unwrap();
        let extensions = Extensions::default();
        let first = installer(directory.path(), &extensions);
        assert_eq!(extensions.current().len(), 1);

        first.uninstall("nz.example.hello".into()).await.unwrap();
        assert!(extensions.current().is_empty());
        let listings = first.listings().await.unwrap();
        assert!(listings[0].is_built_in() && listings[0].installed.is_none());

        // It stays away after a restart.
        let again = installer(directory.path(), &extensions);
        again.apply().await;
        assert!(extensions.current().is_empty());

        again
            .install(BUILT_IN.into(), "nz.example.hello".into(), "1.0.0".into())
            .await
            .unwrap();
        assert_eq!(extensions.current().len(), 1);
        assert!(again.uninstall("nz.example.nothing".into()).await.is_err());
    }

    #[test]
    fn files_that_only_list_installs_still_read() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("extensions.json"),
            r#"[{"store":"kubeslop","id":"nz.example.other","version":"1.0.0"}]"#,
        )
        .unwrap();
        let extensions = Extensions::default();
        let installer = installer(directory.path(), &extensions);
        let saved = installer.saved.try_lock().unwrap();
        assert_eq!(saved.installed.len(), 1);
        assert!(saved.removed.is_empty());
    }
}
