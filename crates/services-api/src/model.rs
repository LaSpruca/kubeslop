use std::{collections::BTreeMap, fmt, sync::Arc};

use serde::{Deserialize, Serialize};

/// The name of a kubeconfig context, or the server's own name for the cluster it runs in.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ContextId(pub Arc<str>);

impl From<&str> for ContextId {
    fn from(name: &str) -> Self {
        Self(name.into())
    }
}

impl fmt::Display for ContextId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextInfo {
    pub id: ContextId,
    pub cluster: String,
    pub server: String,
    /// The file the context came from; empty for an in-cluster backend.
    pub source: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub edit: bool,
    pub shell: bool,
    /// Forwarding ports only makes sense where the backend runs on the user's own computer.
    #[serde(default)]
    pub port_forward: bool,
    /// Whether extensions are installed from the interface. A server installs only what its
    /// Helm values list.
    #[serde(default)]
    pub install_extensions: bool,
}

/// How what comes through a forwarded port is meant to be used. Either way it is passed on as it
/// is; HTTP only means the port can be opened in a browser.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ForwardProtocol {
    #[default]
    Tcp,
    Http,
}

/// What to forward: a port of a pod, of a Service, or of the pods a workload runs.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PortForwardSpec {
    pub target: ObjectRef,
    /// The port as the target knows it: a Service's own port, or a container's.
    pub port: u16,
    /// Where to listen on this computer; a free port is picked when there is none.
    pub local_port: Option<u16>,
    pub protocol: ForwardProtocol,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortForward {
    pub id: String,
    pub spec: PortForwardSpec,
    pub local_port: u16,
    /// The pod connections go to, and the port on it.
    pub pod: String,
    pub pod_port: u16,
    /// Connections open now.
    pub connections: u32,
    /// Why the last connection failed, until one succeeds.
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Connection {
    #[default]
    Disconnected,
    Connecting,
    Connected {
        version: String,
        latency_ms: u32,
    },
    Error(String),
}

/// Identifies a kind the way the API server addresses it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct KindId {
    /// Empty for the core group.
    pub group: Arc<str>,
    pub version: Arc<str>,
    pub plural: Arc<str>,
}

impl KindId {
    pub fn new(group: &str, version: &str, plural: &str) -> Self {
        Self {
            group: group.into(),
            version: version.into(),
            plural: plural.into(),
        }
    }

    pub fn api_version(&self) -> String {
        if self.group.is_empty() {
            self.version.to_string()
        } else {
            format!("{}/{}", self.group, self.version)
        }
    }

    /// Whether the kind owns pods, and so has usage charts, logs and a pod list.
    pub fn runs_pods(&self) -> bool {
        matches!(
            (&*self.group, &*self.plural),
            ("", "pods")
                | (
                    "apps",
                    "deployments" | "statefulsets" | "daemonsets" | "replicasets"
                )
                | ("batch", "jobs" | "cronjobs")
        )
    }

    pub fn scalable(&self) -> bool {
        matches!(
            (&*self.group, &*self.plural),
            ("apps", "deployments" | "statefulsets" | "replicasets")
        )
    }

    pub fn restartable(&self) -> bool {
        matches!(
            (&*self.group, &*self.plural),
            ("apps", "deployments" | "statefulsets" | "daemonsets")
        )
    }

    /// Helm releases, read from the Secrets Helm keeps them in. No cluster serves this kind:
    /// the backend makes it up wherever Secrets can be read.
    pub fn helm_release() -> Self {
        Self::new("helm.sh", "v3", "releases")
    }

    pub fn is_helm_release(&self) -> bool {
        self.is("helm.sh", "releases")
    }

    /// Whether a run can be started by hand.
    pub fn triggerable(&self) -> bool {
        self.is("batch", "cronjobs")
    }

    pub fn is(&self, group: &str, plural: &str) -> bool {
        &*self.group == group && &*self.plural == plural
    }
}

impl fmt::Display for KindId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.api_version(), self.plural)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Kind {
    pub id: KindId,
    pub name: Arc<str>,
    pub namespaced: bool,
    pub custom: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ObjectRef {
    pub context: ContextId,
    pub kind: KindId,
    pub kind_name: Arc<str>,
    /// Empty for cluster-scoped objects.
    pub namespace: Arc<str>,
    pub name: Arc<str>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ResourceQuery {
    pub context: ContextId,
    pub kind: KindId,
    pub namespace: Option<String>,
    pub labels: Option<String>,
    pub fields: Option<String>,
}

impl ResourceQuery {
    pub fn all(context: ContextId, kind: KindId) -> Self {
        Self {
            context,
            kind,
            namespace: None,
            labels: None,
            fields: None,
        }
    }
}

/// A column beyond the name, status, namespace, cluster and age that every table has.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Column {
    pub name: String,
    pub numeric: bool,
}

impl Column {
    pub fn text(name: &str) -> Self {
        Self {
            name: name.into(),
            numeric: false,
        }
    }

    pub fn number(name: &str) -> Self {
        Self {
            name: name.into(),
            numeric: true,
        }
    }
}

/// How worried to be. Shared by the status column, object headers and filters.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
pub enum Tone {
    Error,
    Warning,
    #[default]
    Neutral,
    Good,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub tone: Tone,
    pub text: Arc<str>,
}

impl Status {
    pub fn new(tone: Tone, text: &str) -> Self {
        Self {
            tone,
            text: text.into(),
        }
    }
}

/// The small part of an object that a table shows. The backend keeps and sends only this, which
/// is what keeps a large cluster affordable.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Row {
    pub uid: Arc<str>,
    pub object: ObjectRef,
    pub status: Status,
    /// Seconds since the Unix epoch.
    pub created: i64,
    /// Ready and desired pods.
    pub pods: Option<(u32, u32)>,
    /// Part of the cluster's own machinery rather than something a user deployed.
    pub system: bool,
    pub cells: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ObjectDetail {
    pub row: Row,
    pub columns: Vec<Column>,
    pub resource_version: String,
    /// The manifest as the editor shows it, without server-managed noise.
    pub manifest: String,
    pub labels: BTreeMap<String, String>,
    pub annotations: BTreeMap<String, String>,
    pub conditions: Vec<Condition>,
    pub containers: Vec<Container>,
    pub owners: Vec<ObjectRef>,
    /// Selects the pods this object runs.
    pub pod_selector: Option<String>,
    pub replicas: Option<u32>,
    pub suspended: Option<bool>,
    pub unschedulable: Option<bool>,
    /// Keys only; values stay out of the overview and out of logs.
    pub data_keys: Vec<String>,
    pub facts: Vec<(String, String)>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Condition {
    pub name: String,
    pub holds: bool,
    pub tone: Tone,
    pub reason: String,
    pub message: String,
    pub since: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Container {
    pub name: String,
    pub image: String,
    pub init: bool,
    pub status: Option<Status>,
    pub restarts: u32,
    pub ports: Vec<String>,
    /// Cores.
    pub cpu_request: Option<f64>,
    pub cpu_limit: Option<f64>,
    /// Bytes.
    pub memory_request: Option<f64>,
    pub memory_limit: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LogQuery {
    /// A pod, or anything that runs pods.
    pub object: ObjectRef,
    pub container: Option<String>,
    pub tail: u32,
    pub previous: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogLine {
    pub pod: Arc<str>,
    pub container: Arc<str>,
    /// Milliseconds since the Unix epoch, when the line carried a timestamp.
    pub time: Option<i64>,
    pub text: String,
}

/// Usage over time, from Prometheus or Cloud Monitoring, or else recorded by the backend while
/// anyone is watching.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MetricsSnapshot {
    pub samples: Vec<Sample>,
    pub cpu_request: Option<f64>,
    pub cpu_limit: Option<f64>,
    pub memory_request: Option<f64>,
    pub memory_limit: Option<f64>,
    /// Why there is nothing to show, when there isn't.
    pub unavailable: Option<String>,
    /// Where the usage came from, as the charts say it, such as "Google Cloud Monitoring".
    /// Without one, it was recorded while somebody watched.
    #[serde(default)]
    pub source: Option<String>,
}

impl MetricsSnapshot {
    /// What the pods running now ask for and may use.
    pub fn allotted(&self) -> Allotted {
        Allotted {
            cpu_request: self.cpu_request,
            cpu_limit: self.cpu_limit,
            memory_request: self.memory_request,
            memory_limit: self.memory_limit,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Sample {
    /// Seconds since the Unix epoch.
    pub time: i64,
    /// Cores.
    pub cpu: f64,
    /// Bytes.
    pub memory: f64,
    /// What the pods running then asked for and might use, where that is known. Without it the
    /// snapshot's, for now, are all there is.
    #[serde(default)]
    pub allotted: Option<Allotted>,
}

/// Requests and limits summed over the containers of running pods. One is not set when any
/// container leaves it out, as then there is no total.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Allotted {
    /// Cores.
    pub cpu_request: Option<f64>,
    pub cpu_limit: Option<f64>,
    /// Bytes.
    pub memory_request: Option<f64>,
    pub memory_limit: Option<f64>,
}

/// A Helm release as of its latest revision.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HelmRelease {
    pub revision: u32,
    pub status: Status,
    pub chart: String,
    pub chart_version: String,
    pub app_version: String,
    /// What Helm said it did, such as "Upgrade complete".
    pub description: String,
    /// Seconds since the Unix epoch.
    pub first_deployed: Option<i64>,
    pub last_deployed: Option<i64>,
    pub notes: String,
    /// The values given at install or upgrade, as YAML.
    pub values: String,
    /// Those over the chart's defaults, as the templates saw them.
    pub all_values: String,
    pub manifest: String,
    /// What the manifest made, as far as this cluster serves the kinds.
    pub resources: Vec<ObjectRef>,
    /// Newest first.
    pub history: Vec<HelmRevision>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HelmRevision {
    pub revision: u32,
    pub status: Status,
    pub chart: String,
    pub app_version: String,
    pub updated: Option<i64>,
    pub description: String,
}
