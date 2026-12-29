//! Installing from the Helm values, on a server. The chart turns its `extensions:` list into a
//! ConfigMap, one key for each extension; this watches it, and loads what it lists without the
//! server restarting. Packages are kept on a volume, so a new pod needn't pull them again.
//!
//! Built-in extensions are loaded only when listed, as `version: builtin`: the chart lists
//! those in `builtinExtensions`, which has Helm unless it is taken out.

use std::{collections::HashMap, sync::Arc};

use futures::{FutureExt as _, StreamExt as _, future::BoxFuture};
use k8s_openapi::api::core::v1::ConfigMap;
use kube::{
    Api, Client,
    runtime::{WatchStreamExt as _, watcher},
};
use serde::Deserialize;
use serde_json::Value;
use services::{Extensions, Loaded, extensions::Manager, wasm::Limits};
use services_api::{
    ErrorKind, ServiceError,
    store::{Installed, Listing, values_snippet},
};
use tokio::sync::Mutex;

use crate::{
    Cache, Stores,
    installer::{built_in_listings, listings},
    load,
};

/// What a key of the ConfigMap holds.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    /// A version in the store, or `builtin` for one compiled in, to set its settings.
    pub version: String,
    #[serde(default = "default_store")]
    pub store: String,
    #[serde(default)]
    pub config: Value,
}

fn default_store() -> String {
    "kubeslop".into()
}

/// Reads the ConfigMap's keys, leaving out those that can't be read, and saying why.
pub fn entries(data: &std::collections::BTreeMap<String, String>) -> Vec<(String, Entry)> {
    data.iter()
        .filter_map(|(id, text)| match serde_yaml::from_str::<Entry>(text) {
            Ok(entry) => Some((id.clone(), entry)),
            Err(error) => {
                log::warn!("the extension {id} can't be read from the ConfigMap: {error}");
                None
            }
        })
        .collect()
}

pub struct Reloader {
    stores: Arc<Stores>,
    cache: Cache,
    extensions: Extensions,
    built_in: Vec<Loaded>,
    /// Loaded whatever the ConfigMap says, such as those from a development directory.
    always: Vec<Loaded>,
    /// Held while applying, so that changes are applied one at a time, in order.
    applying: Mutex<()>,
}

impl Reloader {
    /// Until the ConfigMap is read, or without one, every built-in extension is loaded.
    pub fn new(
        stores: Arc<Stores>,
        cache: Cache,
        extensions: Extensions,
        built_in: Vec<Loaded>,
        always: Vec<Loaded>,
    ) -> Arc<Self> {
        extensions.set(services::extensions::merge(built_in.clone(), always.clone()));
        Arc::new(Self {
            stores,
            cache,
            extensions,
            built_in,
            always,
            applying: Mutex::new(()),
        })
    }

    /// Watches the ConfigMap `name` in `namespace` until the server stops, applying each change.
    pub async fn watch(self: Arc<Self>, client: Client, namespace: String, name: String) {
        let api: Api<ConfigMap> = Api::namespaced(client, &namespace);
        let config = watcher::Config::default().fields(&format!("metadata.name={name}"));
        let mut events = watcher(api, config).default_backoff().boxed();
        while let Some(event) = events.next().await {
            match event {
                Ok(watcher::Event::Apply(map) | watcher::Event::InitApply(map)) => {
                    self.apply(&entries(&map.data.unwrap_or_default())).await;
                }
                Ok(watcher::Event::Delete(_)) => self.apply(&[]).await,
                Ok(watcher::Event::Init | watcher::Event::InitDone) => {}
                Err(error) => {
                    log::warn!("can't watch the extensions ConfigMap {namespace}/{name}: {error}")
                }
            }
        }
    }

    /// Loads what `entries` list, in place of what was loaded before.
    pub async fn apply(&self, entries: &[(String, Entry)]) {
        let _applying = self.applying.lock().await;
        let mut loaded = Vec::new();
        let mut keep = HashMap::new();
        for (id, entry) in entries {
            let result = match entry.version.as_str() {
                "builtin" => self.built_in(id, entry),
                _ => self.load_from_store(id, entry).await,
            };
            match result {
                Ok(extension) => {
                    log::info!("loaded the extension {id} {}", entry.version);
                    if entry.version != "builtin" {
                        keep.insert(id.clone(), entry.version.clone());
                    }
                    loaded.push(extension);
                }
                Err(error) => log::warn!(
                    "can't load the extension {id} {}: {}",
                    entry.version,
                    error.message
                ),
            }
        }
        self.extensions
            .set(services::extensions::merge(loaded, self.always.clone()));
        self.cache.prune(&keep).await;
    }

    fn built_in(&self, id: &str, entry: &Entry) -> Result<Loaded, ServiceError> {
        let mut found = self
            .built_in
            .iter()
            .find(|loaded| loaded.info.id == id)
            .cloned()
            .ok_or_else(|| {
                ServiceError::new(ErrorKind::NotFound, "no extension of that id is built in")
            })?;
        // The chart writes `{}` for no config, which leaves the built-in one as it was.
        let empty = entry
            .config
            .as_object()
            .is_some_and(|config| config.is_empty());
        if !entry.config.is_null() && !empty {
            found.config = entry.config.clone();
        }
        Ok(found)
    }

    async fn load_from_store(&self, id: &str, entry: &Entry) -> Result<Loaded, ServiceError> {
        let (listed, version) = self.stores.find(&entry.store, id, &entry.version).await?;
        let path = self.cache.ensure(&self.stores, &listed, &version).await?;
        load(&path, entry.config.clone(), Limits::default()).await
    }
}

impl Manager for Reloader {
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
            match stores {
                Ok(listings) => Ok(built_in.into_iter().chain(listings).collect()),
                Err(error) if !built_in.is_empty() => {
                    log::warn!("no store can be read: {}", error.message);
                    Ok(built_in)
                }
                Err(error) => Err(error),
            }
        }
        .boxed()
    }

    /// A server installs only what its values list, so whoever deploys it decides: this says
    /// what to add.
    fn install(
        &self,
        store: String,
        id: String,
        version: String,
    ) -> BoxFuture<'static, Result<Installed, ServiceError>> {
        async move {
            Ok(Installed::AddToValues(values_snippet(
                &id, &version, &store,
            )))
        }
        .boxed()
    }

    fn uninstall(&self, id: String) -> BoxFuture<'static, Result<(), ServiceError>> {
        async move {
            Err(ServiceError::new(
                ErrorKind::Unsupported,
                format!(
                    "Remove {id} from extensions, or builtinExtensions, in the Helm values to \
                     uninstall it"
                ),
            ))
        }
        .boxed()
    }

    fn installs(&self) -> bool {
        false
    }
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

    #[tokio::test]
    async fn built_in_extensions_take_their_config_from_the_configmap() {
        let directory = tempfile::tempdir().unwrap();
        let extensions = Extensions::default();
        let reloader = Reloader::new(
            Arc::new(Stores::new(Vec::new()).unwrap()),
            Cache::new(directory.path().into()),
            extensions.clone(),
            vec![Loaded::new(Hello, serde_json::json!({ "greeting": "hi" }))],
            Vec::new(),
        );
        assert_eq!(extensions.current()[0].config["greeting"], "hi");

        let configured = |config: &str| {
            let data = [(
                "nz.example.hello".to_string(),
                format!("version: builtin\nconfig: {config}\n"),
            )]
            .into_iter()
            .collect();
            entries(&data)
        };
        reloader.apply(&configured("{ greeting: kia ora }")).await;
        assert_eq!(extensions.current().len(), 1);
        assert_eq!(extensions.current()[0].config["greeting"], "kia ora");

        // What the chart writes for no config leaves the built-in one alone.
        reloader.apply(&configured("{}")).await;
        assert_eq!(extensions.current()[0].config["greeting"], "hi");

        // One that can't be found is left out, and the rest still load.
        let mut both = configured("{}");
        both.push((
            "nz.example.missing".into(),
            Entry {
                version: "1.0.0".into(),
                store: "nowhere".into(),
                config: Value::Null,
            },
        ));
        reloader.apply(&both).await;
        assert_eq!(extensions.current().len(), 1);

        // A built-in one the ConfigMap leaves out is taken away, and comes back when listed.
        reloader.apply(&[]).await;
        assert!(extensions.current().is_empty());
        let listings = reloader.listings().await.unwrap();
        assert_eq!(listings.len(), 1);
        assert!(listings[0].is_built_in() && listings[0].installed.is_none());
        reloader.apply(&configured("{}")).await;
        assert_eq!(extensions.current().len(), 1);
        let listings = reloader.listings().await.unwrap();
        assert_eq!(listings[0].installed.as_deref(), Some("1.0.0"));
    }

    #[test]
    fn the_configmap_says_what_to_load() {
        let data = [
            (
                "nz.laspruca.kubeslop.argocd".to_string(),
                "version: 0.1.0\nconfig:\n  url: https://cd\n".to_string(),
            ),
            (
                "nz.example.builtin".to_string(),
                "version: builtin\nstore: other\n".to_string(),
            ),
            (
                "nz.example.broken".to_string(),
                "- not\n- a map\n".to_string(),
            ),
        ]
        .into_iter()
        .collect();
        let entries = entries(&data);
        assert_eq!(entries.len(), 2);
        let argocd = &entries
            .iter()
            .find(|(id, _)| id.ends_with("argocd"))
            .unwrap()
            .1;
        assert_eq!(argocd.store, "kubeslop");
        assert_eq!(argocd.config, serde_json::json!({ "url": "https://cd" }));
    }
}
