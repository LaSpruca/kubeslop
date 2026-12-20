//! Extensions that add views and actions, and the host they reach clusters through.
//!
//! An extension never sees credentials. It asks the host, which makes the request with the
//! cluster connection of whoever is looking, so the cluster decides what the extension may do
//! for them. Writes are refused outright where changes are turned off.

use std::sync::Arc;

use kubeslop_extension::{Extension, Host, KubeRequest, Level, Method, Target};
use serde_json::Value;
use services_api::{
    ActionResult, CallAnswer, CallKind, ContextId, ErrorKind, ExtensionCall, ExtensionInfo,
    ServiceError, UiNode,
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
        }
    }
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
