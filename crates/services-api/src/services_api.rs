//! The boundary between the user interface and whatever talks to Kubernetes.
//!
//! The UI only ever sees [`Services`]. On the desktop that is the Kubernetes backend in the same
//! process; in the browser it is [`remote::RemoteServices`], which carries the same messages over
//! a socket. Keeping every operation a plain serialisable value is what makes the two
//! interchangeable.

pub mod extension;
pub mod manifest;
pub mod model;
pub mod remote;
pub mod store;

use std::{fmt, pin::Pin, sync::Arc};

use futures::{Stream, future::BoxFuture};
use serde::{Deserialize, Serialize};

pub use extension::*;
pub use manifest::{GOOGLE, Manifest, ManifestLimits, Permissions, Rule};
pub use model::*;

/// Dropping the stream cancels the subscription.
pub type EventStream = Pin<Box<dyn Stream<Item = Event> + Send>>;

pub trait Services: Send + Sync + 'static {
    fn request(&self, request: Request) -> BoxFuture<'static, Result<Response, ServiceError>>;
    fn subscribe(&self, topic: Topic) -> EventStream;
}

pub type ServicesHandle = Arc<dyn Services>;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Request {
    /// What this backend will allow, so the UI can hide what can't work.
    Capabilities,
    /// A Helm release in full: its values, manifest, notes and history.
    HelmRelease {
        object: ObjectRef,
    },
    /// Puts a release back as it was at an earlier revision, with `helm rollback`, which makes
    /// a new revision.
    HelmRollback {
        object: ObjectRef,
        revision: u32,
    },
    /// Removes a release and what it installed, with `helm uninstall`.
    HelmUninstall {
        object: ObjectRef,
    },
    ListContexts,
    /// Every kind the cluster serves, custom resources included.
    Discover {
        context: ContextId,
    },
    GetObject {
        object: ObjectRef,
    },
    /// The JSON schema of a kind, for completion and validation.
    Schema {
        context: ContextId,
        kind: KindId,
    },
    /// Replaces an object with an edited manifest. `resource_version` is the version the edit
    /// started from, so a concurrent change is reported instead of overwritten.
    Apply {
        object: ObjectRef,
        manifest: String,
        resource_version: String,
        dry_run: bool,
    },
    /// Makes a new object of `kind` from a manifest, which names it and, for namespaced kinds,
    /// says where. With `dry_run` the cluster only checks it.
    Create {
        context: ContextId,
        kind: KindId,
        manifest: String,
        dry_run: bool,
    },
    Delete {
        object: ObjectRef,
    },
    Scale {
        object: ObjectRef,
        replicas: u32,
    },
    Restart {
        object: ObjectRef,
    },
    SetSuspended {
        object: ObjectRef,
        suspended: bool,
    },
    SetCordoned {
        object: ObjectRef,
        cordoned: bool,
    },
    /// Starts a Job from a CronJob's template now, as `kubectl create job --from` does, and
    /// answers with it.
    Trigger {
        object: ObjectRef,
    },
    /// Cordons a node and evicts its pods, as `kubectl drain --ignore-daemonsets --force
    /// --delete-emptydir-data` does: DaemonSet pods and the node's static pods stay. Evicting
    /// respects disruption budgets, so it keeps trying for a while before giving up on a pod.
    Drain {
        object: ObjectRef,
    },
    /// Input for a shell opened with [`Topic::Shell`].
    ShellInput {
        session: String,
        #[serde(with = "base64_bytes")]
        data: Vec<u8>,
    },
    ShellResize {
        session: String,
        columns: u16,
        rows: u16,
    },
    /// Starts listening on a port of this computer and passes what arrives to the target.
    StartPortForward(PortForwardSpec),
    StopPortForward {
        id: String,
    },
    /// Asks an extension to draw a view or to do something.
    Extension(ExtensionCall),
    /// Every extension the stores offer.
    ExtensionStore,
    /// Installs a version of an extension from a store, or says how to.
    InstallExtension {
        store: String,
        id: String,
        version: String,
    },
    UninstallExtension {
        id: String,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Response {
    Done,
    Capabilities(Capabilities),
    Contexts(Vec<ContextInfo>),
    Kinds(Vec<Kind>),
    Object(Box<ObjectDetail>),
    Schema(Arc<serde_json::Value>),
    Applied(Box<ObjectDetail>),
    PortForward(PortForward),
    HelmRelease(Box<HelmRelease>),
    Extension(Box<CallAnswer>),
    Listings(Vec<store::Listing>),
    Installed(store::Installed),
}

/// Something that keeps changing.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Topic {
    /// Holds a cluster connection open and reports its state.
    Connection {
        context: ContextId,
    },
    Resources(ResourceQuery),
    Object {
        object: ObjectRef,
    },
    Logs(LogQuery),
    Shell {
        session: String,
        context: ContextId,
        namespace: String,
        pod: String,
        container: Option<String>,
    },
    /// A shell on a node itself, opened from a pod that shares the node's namespaces. The pod
    /// is removed when the shell ends or nobody holds the stream any more.
    NodeShell {
        session: String,
        context: ContextId,
        node: String,
        /// The pod's image, when the default can't be pulled; it needs `nsenter`.
        image: Option<String>,
    },
    Metrics {
        object: ObjectRef,
        /// Seconds back from now. Usage from Prometheus covers this much; usage recorded here
        /// covers what was recorded, whatever this says.
        range: i64,
        /// Where Prometheus is, as `namespace/service[:port]`, or `off` to only record usage
        /// here. Otherwise Cloud Monitoring is asked for a GKE cluster, then a Prometheus is
        /// looked for.
        prometheus: Option<String>,
    },
    /// Every port being forwarded, across all clusters.
    PortForwards,
    /// The extensions loaded, again whenever they change.
    Extensions,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Event {
    Connection(Connection),
    /// Replaces everything received before it on the same topic.
    Snapshot {
        columns: Vec<Column>,
        rows: Vec<Arc<Row>>,
    },
    Changes {
        upserted: Vec<Arc<Row>>,
        removed: Vec<String>,
    },
    Object(Box<ObjectDetail>),
    ObjectDeleted,
    Logs(Vec<LogLine>),
    ShellOutput(#[serde(with = "base64_bytes")] Vec<u8>),
    ShellExited(Option<String>),
    Metrics(MetricsSnapshot),
    PortForwards(Vec<PortForward>),
    Extensions(Vec<ExtensionInfo>),
    /// The topic is failing but still being retried.
    Failed(ServiceError),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceError {
    pub kind: ErrorKind,
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ErrorKind {
    Disconnected,
    Forbidden,
    NotFound,
    /// The object changed since the edit started.
    Conflict,
    /// The cluster or the parser rejected the manifest.
    Invalid,
    Unsupported,
    Other,
}

impl ServiceError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    pub fn disconnected() -> Self {
        Self::new(
            ErrorKind::Disconnected,
            "The connection to the backend was lost",
        )
    }
}

impl fmt::Display for ServiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ServiceError {}

/// Bytes as base64 text. As JSON's default list of numbers they would take up to four times as
/// much, and terminals can print a lot.
mod base64_bytes {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(deserializer)?;
        STANDARD.decode(text).map_err(D::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_bytes_travel_as_base64() {
        let output = Event::ShellOutput(b"\x1b[1mhi\xff".to_vec());
        let json = serde_json::to_string(&output).unwrap();
        assert_eq!(json, r#"{"ShellOutput":"G1sxbWhp/w=="}"#);
        let back: Event = serde_json::from_str(&json).unwrap();
        assert!(matches!(back, Event::ShellOutput(bytes) if bytes == b"\x1b[1mhi\xff"));

        let input = Request::ShellInput {
            session: "s".into(),
            data: vec![3],
        };
        let json = serde_json::to_string(&input).unwrap();
        assert!(json.contains(r#""data":"Aw==""#), "{json}");
        assert!(matches!(
            serde_json::from_slice::<Request>(json.as_bytes()).unwrap(),
            Request::ShellInput { data, .. } if data == [3]
        ));
    }
}
