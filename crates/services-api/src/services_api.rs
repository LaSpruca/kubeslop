//! The boundary between the user interface and whatever talks to Kubernetes.
//!
//! The UI only ever sees [`Services`]. On the desktop that is the Kubernetes backend in the same
//! process; in the browser it is [`remote::RemoteServices`], which carries the same messages over
//! a socket. Keeping every operation a plain serialisable value is what makes the two
//! interchangeable.

pub mod model;
pub mod remote;

use std::{fmt, pin::Pin, sync::Arc};

use futures::{Stream, future::BoxFuture};
use serde::{Deserialize, Serialize};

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
    /// Input for a shell opened with [`Topic::Shell`].
    ShellInput {
        session: String,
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
    Metrics {
        object: ObjectRef,
    },
    /// Every port being forwarded, across all clusters.
    PortForwards,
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
    ShellOutput(Vec<u8>),
    ShellExited(Option<String>),
    Metrics(MetricsSnapshot),
    PortForwards(Vec<PortForward>),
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
