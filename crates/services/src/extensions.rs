//! Extensions that add views and actions, and the host they reach clusters through.
//!
//! An extension never sees credentials. It asks the host, which makes the request with the
//! cluster connection of whoever is looking, so the cluster decides what the extension may do
//! for them. Writes are refused outright where changes are turned off.

use std::sync::Arc;

use futures::future::BoxFuture;

use kubeslop_extension::{Extension, Host, KubeRequest, Level, Method, Target};
use serde_json::Value;
use services_api::{
    ActionResult, CallAnswer, CallKind, ContextId, ErrorKind, ExtensionCall, ExtensionInfo,
    ServiceError, UiNode,
};
use services_api::{
    Manifest, Permissions,
    store::{Installed, Listing},
};
use tokio::{runtime::Handle, sync::watch};

use crate::cluster::Cluster;

/// Something that runs an extension's calls: one compiled in, or one loaded as WebAssembly.
pub trait Runnable: Send + Sync + 'static {
    fn info(&self) -> ExtensionInfo;

    fn render(
        &self,
        host: Arc<dyn Host + Send + Sync>,
        target: &Target,
        view: &str,
        input: &Value,
    ) -> Result<UiNode, ServiceError>;

    fn invoke(
        &self,
        host: Arc<dyn Host + Send + Sync>,
        target: &Target,
        action: &str,
        input: &Value,
    ) -> Result<ActionResult, ServiceError>;
}

/// An extension compiled into kubeslop.
struct Native(Arc<dyn Extension>);

impl Runnable for Native {
    fn info(&self) -> ExtensionInfo {
        self.0.info()
    }

    fn render(
        &self,
        host: Arc<dyn Host + Send + Sync>,
        target: &Target,
        view: &str,
        input: &Value,
    ) -> Result<UiNode, ServiceError> {
        self.0.render(&*host, target, view, input)
    }

    fn invoke(
        &self,
        host: Arc<dyn Host + Send + Sync>,
        target: &Target,
        action: &str,
        input: &Value,
    ) -> Result<ActionResult, ServiceError> {
        self.0.invoke(&*host, target, action, input)
    }
}

/// An extension ready to be called, with the settings it was installed with.
#[derive(Clone)]
pub struct Loaded {
    pub runnable: Arc<dyn Runnable>,
    pub info: ExtensionInfo,
    pub config: Value,
    /// What it says it may do. Compiled in extensions have none, and are trusted.
    pub manifest: Option<Arc<Manifest>>,
}

impl Loaded {
    /// One compiled into kubeslop.
    pub fn new(extension: impl Extension, config: Value) -> Self {
        Self::shared(Arc::new(Native(Arc::new(extension))), config)
    }

    pub fn shared(runnable: Arc<dyn Runnable>, config: Value) -> Self {
        let info = runnable.info();
        Self {
            runnable,
            info,
            config,
            manifest: None,
        }
    }

    /// Holds it to what its manifest allows.
    pub fn with_manifest(self, manifest: Manifest) -> Self {
        Self {
            manifest: Some(Arc::new(manifest)),
            ..self
        }
    }
}

/// What installs extensions: from the interface on the desktop, from the Helm values on a
/// server. Without one, there are no stores and nothing to install.
pub trait Manager: Send + Sync + 'static {
    /// Every extension the stores offer, with what is installed.
    fn listings(&self) -> BoxFuture<'static, Result<Vec<Listing>, ServiceError>>;

    fn install(
        &self,
        store: String,
        id: String,
        version: String,
    ) -> BoxFuture<'static, Result<Installed, ServiceError>>;

    fn uninstall(&self, id: String) -> BoxFuture<'static, Result<(), ServiceError>>;

    /// Whether the interface installs extensions, rather than being told how to.
    fn installs(&self) -> bool;
}

/// The extensions compiled in, with those installed taking the place of any of the same id.
pub fn merge(built_in: Vec<Loaded>, installed: Vec<Loaded>) -> Vec<Loaded> {
    let mut merged: Vec<_> = built_in
        .into_iter()
        .filter(|loaded| {
            installed
                .iter()
                .all(|other| other.info.id != loaded.info.id)
        })
        .collect();
    merged.extend(installed);
    merged
}

/// The extensions there are now. Shared by every backend made from it, so one change reaches
/// everybody signed in.
#[derive(Clone)]
pub struct Extensions(Arc<watch::Sender<Arc<[Loaded]>>>);

impl Default for Extensions {
    fn default() -> Self {
        Self(Arc::new(watch::Sender::new(Arc::new([]))))
    }
}

impl Extensions {
    /// Replaces them all, telling everybody listening.
    pub fn set(&self, loaded: Vec<Loaded>) {
        self.0.send_replace(loaded.into());
    }

    pub fn current(&self) -> Arc<[Loaded]> {
        self.0.borrow().clone()
    }

    pub fn infos(&self) -> Vec<ExtensionInfo> {
        self.current()
            .iter()
            .map(|loaded| loaded.info.clone())
            .collect()
    }

    pub fn find(&self, id: &str) -> Result<Loaded, ServiceError> {
        self.current()
            .iter()
            .find(|loaded| loaded.info.id == id)
            .cloned()
            .ok_or_else(|| {
                ServiceError::new(
                    ErrorKind::NotFound,
                    format!("There is no extension called {id} here"),
                )
            })
    }

    pub fn changes(&self) -> watch::Receiver<Arc<[Loaded]>> {
        self.0.subscribe()
    }
}

/// Runs a call on a thread where waiting is allowed, since extensions are written as plain
/// functions.
pub async fn call(
    loaded: Loaded,
    cluster: Arc<Cluster>,
    call: ExtensionCall,
    runtime: Handle,
    edit: bool,
) -> Result<CallAnswer, ServiceError> {
    let host = ClusterHost {
        cluster,
        runtime: runtime.clone(),
        edit,
        config: loaded.config.clone(),
        extension: loaded.info.id.clone(),
        permissions: loaded
            .manifest
            .as_ref()
            .map(|manifest| Arc::new(manifest.permissions.clone())),
    };
    let target = Target {
        context: call.context,
        object: call.object,
    };
    let (runnable, host) = (loaded.runnable, Arc::new(host));
    runtime
        .spawn_blocking(move || match call.kind {
            CallKind::Render { view, input } => runnable
                .render(host, &target, &view, &input)
                .map(CallAnswer::View),
            CallKind::Invoke { action, input } => runnable
                .invoke(host, &target, &action, &input)
                .map(CallAnswer::Done),
        })
        .await
        .map_err(|error| ServiceError::new(ErrorKind::Other, error.to_string()))?
}

/// Reaches one cluster for an extension, as the person looking.
pub struct ClusterHost {
    pub cluster: Arc<Cluster>,
    pub runtime: Handle,
    pub edit: bool,
    pub config: Value,
    pub extension: String,
    /// What the extension may ask for, when it is held to a manifest.
    pub permissions: Option<Arc<Permissions>>,
}

impl ClusterHost {
    fn context(&self) -> &ContextId {
        &self.cluster.context
    }
}

impl Host for ClusterHost {
    fn kubernetes(&self, request: KubeRequest) -> Result<Value, ServiceError> {
        if request.context != *self.context() {
            return Err(ServiceError::new(
                ErrorKind::Forbidden,
                "An extension can only reach the cluster it was asked about",
            ));
        }
        if request.method.writes() && !self.edit {
            return Err(ServiceError::new(
                ErrorKind::Forbidden,
                "Changes are turned off here",
            ));
        }
        if !request.path.starts_with('/') {
            return Err(ServiceError::new(
                ErrorKind::Invalid,
                "A path starts with /",
            ));
        }
        if let Some(permissions) = &self.permissions {
            permitted(permissions, request.method, &request.path)?;
        }
        let method = match request.method {
            Method::Get => http::Method::GET,
            Method::Post => http::Method::POST,
            Method::Put => http::Method::PUT,
            Method::Patch => http::Method::PATCH,
            Method::Delete => http::Method::DELETE,
        };
        let cluster = self.cluster.clone();
        self.runtime
            .block_on(async move { cluster.send(method, &request.path, request.body).await })
    }

    fn config(&self) -> Value {
        self.config.clone()
    }

    fn log(&self, level: Level, message: &str) {
        let level = match level {
            Level::Error => log::Level::Error,
            Level::Warn => log::Level::Warn,
            Level::Info => log::Level::Info,
            Level::Debug => log::Level::Debug,
        };
        log::log!(level, "{}: {message}", self.extension);
    }
}

/// What a request does, as RBAC names it.
#[derive(Debug, PartialEq, Eq)]
enum Attributes<'a> {
    /// Discovery, the version and OpenAPI documents: what any client may read.
    Public,
    Resource {
        group: &'a str,
        /// With its subresource, such as `pods/log`.
        resource: String,
        verb: &'static str,
    },
}

/// Names what a request to `path` does, or `None` for paths that are neither resources nor
/// public.
fn attributes(method: Method, path: &str) -> Option<Attributes<'_>> {
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    let rest = match segments.as_slice() {
        ["api"] | ["apis"] | ["api", _] | ["apis", _] | ["apis", _, _] | ["version"] => {
            return (method == Method::Get).then_some(Attributes::Public);
        }
        ["openapi", ..] => return (method == Method::Get).then_some(Attributes::Public),
        ["api", _, rest @ ..] => ("", rest),
        ["apis", group, _, rest @ ..] => (*group, rest),
        _ => return None,
    };
    let (group, rest) = rest;
    let rest = match rest {
        ["namespaces", _, rest @ ..] if !rest.is_empty() => rest,
        rest => rest,
    };
    let (resource, name, sub) = match rest {
        [resource] => (*resource, None, None),
        [resource, name] => (*resource, Some(*name), None),
        [resource, name, sub] => (*resource, Some(*name), Some(*sub)),
        _ => return None,
    };
    if resource.is_empty() || name.is_some_and(str::is_empty) {
        return None;
    }
    let watching = query
        .split('&')
        .any(|pair| pair == "watch=true" || pair == "watch=1");
    let verb = match (method, name) {
        (Method::Get, Some(_)) => "get",
        (Method::Get, None) if watching => "watch",
        (Method::Get, None) => "list",
        (Method::Post, _) => "create",
        (Method::Put, _) => "update",
        (Method::Patch, _) => "patch",
        (Method::Delete, Some(_)) => "delete",
        (Method::Delete, None) => "deletecollection",
    };
    let resource = match sub {
        Some(sub) => format!("{resource}/{sub}"),
        None => resource.to_string(),
    };
    Some(Attributes::Resource {
        group,
        resource,
        verb,
    })
}

/// Refuses requests beyond what the manifest allows.
fn permitted(permissions: &Permissions, method: Method, path: &str) -> Result<(), ServiceError> {
    let refused = |what: String| {
        ServiceError::new(
            ErrorKind::Forbidden,
            format!("The extension's manifest doesn't let it {what}"),
        )
    };
    match attributes(method, path) {
        Some(Attributes::Public) => Ok(()),
        Some(Attributes::Resource {
            group,
            resource,
            verb,
        }) => match permissions.allows(group, &resource, verb) {
            true => Ok(()),
            false if group.is_empty() => Err(refused(format!("{verb} {resource}"))),
            false => Err(refused(format!("{verb} {resource} in {group}"))),
        },
        None => Err(refused(format!("reach {path}"))),
    }
}

#[cfg(test)]
mod tests {
    use services_api::Rule;

    use super::*;

    fn resource(group: &str, resource: &str, verb: &'static str) -> Option<Attributes<'static>> {
        Some(Attributes::Resource {
            group: Box::leak(group.to_string().into_boxed_str()),
            resource: resource.into(),
            verb,
        })
    }

    #[test]
    fn requests_are_named_as_rbac_names_them() {
        use Method::*;
        assert_eq!(attributes(Get, "/apis"), Some(Attributes::Public));
        assert_eq!(attributes(Get, "/apis/apps/v1"), Some(Attributes::Public));
        assert_eq!(attributes(Post, "/apis/apps/v1"), None);
        assert_eq!(
            attributes(Get, "/api/v1/pods"),
            resource("", "pods", "list")
        );
        assert_eq!(
            attributes(
                Get,
                "/api/v1/namespaces/shop/pods?watch=true&labelSelector=a"
            ),
            resource("", "pods", "watch")
        );
        assert_eq!(
            attributes(Get, "/api/v1/namespaces/shop/pods/web-0/log"),
            resource("", "pods/log", "get")
        );
        assert_eq!(
            attributes(Get, "/api/v1/namespaces"),
            resource("", "namespaces", "list")
        );
        assert_eq!(
            attributes(Delete, "/api/v1/namespaces/shop"),
            resource("", "namespaces", "delete")
        );
        assert_eq!(
            attributes(
                Patch,
                "/apis/argoproj.io/v1alpha1/namespaces/argocd/applications/shop"
            ),
            resource("argoproj.io", "applications", "patch")
        );
        assert_eq!(
            attributes(Delete, "/apis/apps/v1/namespaces/shop/deployments"),
            resource("apps", "deployments", "deletecollection")
        );
        assert_eq!(attributes(Get, "/healthz"), None);
        assert_eq!(attributes(Get, "/api/v1/namespaces/shop/pods/a/b/c"), None);
    }

    #[test]
    fn the_manifest_limits_what_an_extension_reaches() {
        let permissions = Permissions {
            kubernetes: vec![Rule {
                api_groups: vec!["argoproj.io".into()],
                resources: vec!["applications".into()],
                verbs: vec!["get".into(), "patch".into()],
            }],
            secrets: false,
        };
        let path = "/apis/argoproj.io/v1alpha1/namespaces/argocd/applications/shop";
        assert!(permitted(&permissions, Method::Get, path).is_ok());
        assert!(permitted(&permissions, Method::Patch, path).is_ok());
        assert!(permitted(&permissions, Method::Get, "/apis/argoproj.io/v1alpha1").is_ok());
        let refused = permitted(&permissions, Method::Delete, path).unwrap_err();
        assert_eq!(refused.kind, ErrorKind::Forbidden);
        assert!(
            refused
                .message
                .contains("delete applications in argoproj.io")
        );
        assert!(permitted(&permissions, Method::Get, "/api/v1/namespaces/a/secrets/b").is_err());
        assert!(permitted(&permissions, Method::Get, "/logs/").is_err());
    }
}
