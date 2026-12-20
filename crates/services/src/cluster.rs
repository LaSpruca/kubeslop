//! One cluster: how to reach it and what it serves.

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::{Duration, Instant},
};

use kube::{
    Api, Client, Config,
    api::{ApiResource, DynamicObject, ListParams},
    config::{ExecConfig, KubeConfigOptions, Kubeconfig},
    core::discovery::Scope,
    discovery::Discovery,
};
use parking_lot::Mutex;
use serde_json::{Value, value::RawValue};
use services_api::{Column, Connection, ContextId, ErrorKind, Kind, KindId, ServiceError};
use tokio::sync::{OnceCell, mpsc, watch};

use crate::{
    Identity,
    project::{self, PrinterColumn, Projector},
    streams::Recordings,
    watch::Lists,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Long enough for exec plugins that open a browser to sign in.
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(90);
const CHECK_EVERY: Duration = Duration::from_secs(10);
const LONGEST_RETRY: Duration = Duration::from_secs(30);

/// The variable that holds the `PATH` outside the sandbox, when there is one.
pub const HOST_PATH: &str = "KUBESLOP_HOST_PATH";

/// Where the details of a cluster come from.
#[derive(Clone)]
pub enum Source {
    Kubeconfig {
        config: Arc<Kubeconfig>,
        context: String,
    },
    /// The service account of the pod this runs in, optionally acting as somebody else.
    InCluster { identity: Option<Identity> },
}

type Printers = HashMap<(Arc<str>, Arc<str>), Arc<[PrinterColumn]>>;

pub struct Cluster {
    pub context: ContextId,
    source: Source,
    client: OnceCell<Client>,
    /// For calls that retry in their own way. The usual client tries a refused request again
    /// for minutes, which would hide the reason for giving up behind a long wait.
    client_without_retries: OnceCell<Client>,
    kinds: Mutex<Option<Arc<[Kind]>>>,
    /// Held while discovering, so views opening together share one discovery.
    discovering: tokio::sync::Mutex<()>,
    printers: Mutex<Printers>,
    schemas: Mutex<HashMap<KindId, Arc<Value>>>,
    /// The OpenAPI document fetched last, by path. The kinds of one API group share a document
    /// of several megabytes, and are often opened one after another.
    document: Mutex<Option<(String, Arc<str>)>>,
    /// Counts the times the cluster came back, because a connection that died while the
    /// computer slept can look open for minutes.
    recovered: watch::Sender<u64>,
    /// What is being watched through this connection.
    pub lists: Lists,
    pub recordings: Recordings,
    /// Where Prometheus was found, if it was, so each chart needn't look again.
    pub prometheus: crate::prometheus::Found,
    /// What extensions keep for this cluster, one value of each type.
    kept: Mutex<HashMap<std::any::TypeId, Arc<dyn std::any::Any + Send + Sync>>>,
    /// Set once kubeconfig says to reach this context in another way.
    successor: watch::Sender<Option<Arc<Cluster>>>,
}

pub fn error(error: &kube::Error) -> ServiceError {
    let kube::Error::Api(status) = error else {
        return ServiceError::new(ErrorKind::Disconnected, root_cause(error));
    };
    let kind = match status.code {
        401 | 403 => ErrorKind::Forbidden,
        404 => ErrorKind::NotFound,
        409 => ErrorKind::Conflict,
        400 | 422 => ErrorKind::Invalid,
        405 | 501 => ErrorKind::Unsupported,
        _ => ErrorKind::Other,
    };
    let message = match status.message.as_str() {
        "" => format!(
            "The cluster answered with {} {}",
            status.code, status.reason
        ),
        message => message.to_string(),
    };
    ServiceError::new(kind, message)
}

/// The innermost message says what went wrong; the layers around it only say where.
fn root_cause(error: &dyn std::error::Error) -> String {
    let mut cause = error;
    while let Some(next) = cause.source() {
        cause = next;
    }
    match cause.to_string() {
        message if message.is_empty() => error.to_string(),
        message => message,
    }
}

/// Sign-in helpers are installed on the system, where a Flatpak can't see them.
fn run_outside_sandbox(helper: &mut ExecConfig, path: Option<String>) {
    let Some(program) = helper.command.take() else {
        return;
    };
    // Variables don't cross over by themselves. This one is only set when the helper starts.
    let script = "exec flatpak-spawn --host --watch-bus \
                  \"--env=KUBERNETES_EXEC_INFO=$KUBERNETES_EXEC_INFO\" \"$@\"";
    let mut arguments = vec!["-c".into(), script.into(), "sh".into()];
    arguments.extend(path.map(|path| format!("--env=PATH={path}")));
    for variable in helper.env.iter().flatten() {
        if let (Some(name), Some(value)) = (variable.get("name"), variable.get("value")) {
            arguments.push(format!("--env={name}={value}"));
        }
    }
    arguments.push(program);
    arguments.extend(helper.args.take().into_iter().flatten());
    helper.command = Some("sh".into());
    helper.args = Some(arguments);
}

/// A client for `config`. Building one can run a sign-in helper, which blocks until it is done.
pub async fn connect(config: Config) -> Result<Client, ServiceError> {
    let failed = |message: String| ServiceError::new(ErrorKind::Disconnected, message);
    let built = tokio::task::spawn_blocking({
        let runtime = tokio::runtime::Handle::current();
        move || {
            let _entered = runtime.enter();
            Client::try_from(config)
        }
    });
    match tokio::time::timeout(SIGN_IN_TIMEOUT, built).await {
        Ok(Ok(client)) => client.map_err(|error| failed(root_cause(&error))),
        Ok(Err(panic)) => Err(failed(panic.to_string())),
        Err(_) => Err(failed("Signing in took too long".into())),
    }
}

/// The server and user of a context, which is all that connecting depends on: other contexts, the
/// current one and its namespace can change without disturbing anything.
///
/// Only for comparing in memory. This holds credentials and is never shown.
fn access(config: &Kubeconfig, context: &str) -> Option<(Value, Value)> {
    let context = config.contexts.iter().find(|known| known.name == context)?;
    let context = context.context.as_ref()?;
    let cluster = config
        .clusters
        .iter()
        .find(|cluster| cluster.name == context.cluster)
        .and_then(|cluster| cluster.cluster.as_ref());
    let user = config
        .auth_infos
        .iter()
        .find(|user| Some(&user.name) == context.user.as_ref())
        .and_then(|user| user.auth_info.as_ref());
    let mut cluster = serde_json::to_value(cluster).ok()?;
    // Notes by other tools, such as when minikube last wrote the file.
    if let Some(cluster) = cluster.as_object_mut() {
        cluster.remove("extensions");
    }
    Some((cluster, serde_json::to_value(user).ok()?))
}

pub fn resource(kind: &Kind) -> ApiResource {
    ApiResource {
        group: kind.id.group.to_string(),
        version: kind.id.version.to_string(),
        api_version: kind.id.api_version(),
        kind: kind.name.to_string(),
        plural: kind.id.plural.to_string(),
    }
}

impl Cluster {
    pub fn new(context: ContextId, source: Source) -> Self {
        Self {
            context,
            source,
            client: OnceCell::new(),
            client_without_retries: OnceCell::new(),
            kinds: Mutex::default(),
            discovering: tokio::sync::Mutex::new(()),
            printers: Mutex::default(),
            schemas: Mutex::default(),
            document: Mutex::default(),
            recovered: watch::Sender::new(0),
            lists: Lists::default(),
            recordings: Recordings::default(),
            prometheus: Default::default(),
            kept: Mutex::default(),
            successor: watch::Sender::new(None),
        }
    }

    /// The value of type `T` kept for this cluster, made the first time it is asked for. Lets
    /// a metrics source or extension remember things per cluster without the cluster knowing it.
    pub fn kept<T: Default + Send + Sync + 'static>(&self) -> Arc<T> {
        let mut kept = self.kept.lock();
        let value = kept
            .entry(std::any::TypeId::of::<T>())
            .or_insert_with(|| Arc::new(T::default()))
            .clone();
        value.downcast().expect("kept by its own type")
    }

    pub fn replace_with(&self, successor: Arc<Cluster>) {
        self.successor.send_replace(Some(successor));
    }

    /// Resolves once this connection is out of date, with the one to use instead.
    pub async fn replaced(&self) -> Arc<Cluster> {
        let mut successor = self.successor.subscribe();
        loop {
            let current = successor.borrow_and_update().clone();
            if let Some(cluster) = current {
                return cluster;
            }
            if successor.changed().await.is_err() {
                futures::future::pending::<()>().await;
            }
        }
    }

    /// Whether two contexts of the same name would connect in the same way.
    pub fn same_access(&self, other: &Self) -> bool {
        match (&self.source, &other.source) {
            (
                Source::Kubeconfig {
                    config: a,
                    context: first,
                },
                Source::Kubeconfig {
                    config: b,
                    context: second,
                },
            ) => first == second && access(a, first) == access(b, second),
            (Source::InCluster { identity: a }, Source::InCluster { identity: b }) => a == b,
            _ => false,
        }
    }

    async fn config(&self) -> Result<Config, String> {
        let mut config = match &self.source {
            Source::Kubeconfig { config, context } => {
                let options = KubeConfigOptions {
                    context: Some(context.clone()),
                    ..KubeConfigOptions::default()
                };
                Config::from_custom_kubeconfig(Kubeconfig::clone(config), &options)
                    .await
                    .map_err(|error| root_cause(&error))?
            }
            Source::InCluster { identity } => {
                let mut config = Config::incluster().map_err(|error| root_cause(&error))?;
                if let Some(identity) = identity {
                    config.auth_info.impersonate = Some(identity.user.clone());
                    config.auth_info.impersonate_groups = Some(identity.groups.clone());
                }
                config
            }
        };
        if let Some(helper) = &mut config.auth_info.exec
            && std::path::Path::new("/.flatpak-info").exists()
        {
            run_outside_sandbox(helper, std::env::var(HOST_PATH).ok());
        }
        config.connect_timeout = Some(CONNECT_TIMEOUT);
        Ok(config)
    }

    /// Arguments that point a `helm` or `kubectl` at this context, and the kubeconfig file they
    /// name, which is removed when it is dropped. The file holds the credentials, so only its
    /// owner can read it.
    pub fn command_line_access(
        &self,
    ) -> Result<(Vec<String>, Option<tempfile::TempPath>), ServiceError> {
        let failed = |error: String| ServiceError::new(ErrorKind::Other, error);
        match &self.source {
            Source::Kubeconfig { config, context } => {
                let text =
                    serde_yaml::to_string(&**config).map_err(|error| failed(error.to_string()))?;
                let mut file = tempfile::Builder::new()
                    .prefix("kubeslop-")
                    .suffix(".kubeconfig")
                    .tempfile()
                    .map_err(|error| failed(error.to_string()))?;
                std::io::Write::write_all(&mut file, text.as_bytes())
                    .map_err(|error| failed(error.to_string()))?;
                let path = file.into_temp_path();
                let arguments = vec![
                    "--kubeconfig".into(),
                    path.display().to_string(),
                    "--kube-context".into(),
                    context.clone(),
                ];
                Ok((arguments, Some(path)))
            }
            // Inside a pod, `helm` finds the service account by itself.
            Source::InCluster { identity } => {
                let mut arguments = Vec::new();
                if let Some(identity) = identity {
                    arguments.extend(["--kube-as-user".into(), identity.user.clone()]);
                    for group in &identity.groups {
                        arguments.extend(["--kube-as-group".into(), group.clone()]);
                    }
                }
                Ok((arguments, None))
            }
        }
    }

    pub async fn client(&self) -> Result<Client, ServiceError> {
        self.client
            .get_or_try_init(|| self.build(true))
            .await
            .cloned()
    }

    /// A client that answers with the first refusal, for callers that try again themselves.
    pub async fn client_without_retries(&self) -> Result<Client, ServiceError> {
        let client = self
            .client_without_retries
            .get_or_try_init(|| self.build(false));
        client.await.cloned()
    }

    async fn build(&self, retries: bool) -> Result<Client, ServiceError> {
        let failed = |message: String| ServiceError::new(ErrorKind::Disconnected, message);
        let mut config = self.config().await.map_err(failed)?;
        config.default_retry = retries;
        connect(config).await
    }

    /// The names a kubeconfig gives this context and its cluster, which for GKE say where the
    /// cluster is. Nothing when running inside a cluster.
    pub fn kubeconfig_names(&self) -> Vec<String> {
        let Source::Kubeconfig { config, context } = &self.source else {
            return Vec::new();
        };
        let cluster = config
            .contexts
            .iter()
            .find(|known| known.name == *context)
            .and_then(|known| Some(known.context.as_ref()?.cluster.clone()));
        std::iter::once(context.clone()).chain(cluster).collect()
    }

    pub fn in_cluster(&self) -> bool {
        matches!(self.source, Source::InCluster { .. })
    }

    /// A client for a Google API at `url`, signed in the way this context signs in to its
    /// cluster, when that is with `gke-gcloud-auth-plugin`: its token is a Google one. The plugin
    /// is asked again whenever the token runs out.
    pub async fn google_client(&self, url: &str) -> Result<Option<Client>, ServiceError> {
        let failed = |message: String| ServiceError::new(ErrorKind::Other, message);
        let mut config = self.config().await.map_err(failed)?;
        let signs_in_with_gke = config.auth_info.exec.as_ref().is_some_and(|helper| {
            std::iter::once(helper.command.as_deref().unwrap_or_default())
                .chain(helper.args.iter().flatten().map(String::as_str))
                .any(|part| part.contains("gke-gcloud-auth-plugin"))
        });
        if !signs_in_with_gke {
            return Ok(None);
        }
        config.cluster_url = url
            .parse()
            .map_err(|_| failed(format!("{url} isn't a URL")))?;
        // The cluster's own certificate authority has nothing to say about Google's.
        config.root_cert = None;
        config.root_cert_file = None;
        config.tls_server_name = None;
        config.accept_invalid_certs = false;
        config.auth_info.impersonate = None;
        config.auth_info.impersonate_groups = None;
        connect(config).await.map(Some)
    }

    pub async fn api(
        &self,
        kind: &Kind,
        namespace: &str,
    ) -> Result<Api<DynamicObject>, ServiceError> {
        let client = self.client().await?;
        let resource = resource(kind);
        Ok(match namespace {
            "" => Api::all_with(client, &resource),
            namespace => Api::namespaced_with(client, namespace, &resource),
        })
    }

    pub fn recoveries(&self) -> watch::Receiver<u64> {
        self.recovered.subscribe()
    }

    /// Reports the state of the connection until nobody listens any more.
    pub async fn monitor(&self, events: mpsc::Sender<services_api::Event>) {
        let mut retry = Duration::from_secs(2);
        let mut reported = Connection::Connecting;
        if events
            .send(services_api::Event::Connection(reported.clone()))
            .await
            .is_err()
        {
            return;
        }
        loop {
            let started = Instant::now();
            let checked = tokio::time::timeout(CONNECT_TIMEOUT + SIGN_IN_TIMEOUT, async {
                let client = self.client().await?;
                let version = tokio::time::timeout(CONNECT_TIMEOUT, client.apiserver_version());
                let version = version.await.map_err(|_| {
                    ServiceError::new(
                        ErrorKind::Disconnected,
                        "The cluster did not answer in time",
                    )
                })?;
                version.map_err(|cause| error(&cause))
            });
            let (connection, wait) = match checked.await {
                Ok(Ok(version)) => {
                    retry = Duration::from_secs(2);
                    let latency_ms = match &reported {
                        // Small changes aren't worth redrawing for.
                        Connection::Connected { latency_ms, .. }
                            if started
                                .elapsed()
                                .as_millis()
                                .abs_diff(u128::from(*latency_ms))
                                < 20 =>
                        {
                            *latency_ms
                        }
                        _ => started.elapsed().as_millis() as u32,
                    };
                    let connected = Connection::Connected {
                        version: version.git_version,
                        latency_ms,
                    };
                    (connected, CHECK_EVERY)
                }
                Ok(Err(error)) => {
                    let wait = retry;
                    retry = (retry * 2).min(LONGEST_RETRY);
                    (Connection::Error(error.message), wait)
                }
                Err(_) => (
                    Connection::Error("The cluster did not answer in time".into()),
                    retry,
                ),
            };
            if connection != reported {
                let was_lost = matches!(reported, Connection::Error(_));
                if was_lost && matches!(connection, Connection::Connected { .. }) {
                    self.recovered.send_modify(|times| *times += 1);
                }
                reported = connection.clone();
                if events
                    .send(services_api::Event::Connection(connection))
                    .await
                    .is_err()
                {
                    return;
                }
            }
            tokio::time::sleep(wait).await;
        }
    }

    pub async fn kinds(&self) -> Result<Arc<[Kind]>, ServiceError> {
        if let Some(kinds) = self.kinds.lock().clone() {
            return Ok(kinds);
        }
        let _discovering = self.discovering.lock().await;
        // Someone else may have discovered them while this waited.
        if let Some(kinds) = self.kinds.lock().clone() {
            return Ok(kinds);
        }
        self.discover_now().await
    }

    /// Asks the cluster again, so that newly installed kinds show up on reconnecting.
    pub async fn discover(&self) -> Result<Arc<[Kind]>, ServiceError> {
        let _discovering = self.discovering.lock().await;
        self.discover_now().await
    }

    async fn discover_now(&self) -> Result<Arc<[Kind]>, ServiceError> {
        let client = self.client().await?;
        // One request on current clusters; one for each API group on older ones.
        let discovery = match Discovery::new(client.clone()).run_aggregated().await {
            // Clusters too old for aggregated discovery can answer with an empty one.
            Ok(discovery) if discovery.groups().next().is_some() => discovery,
            _ => Discovery::new(client)
                .run()
                .await
                .map_err(|cause| error(&cause))?,
        };
        let mut kinds = BTreeMap::new();
        for group in discovery.groups() {
            for (resource, capabilities) in group.recommended_resources() {
                let does = |verb: &str| capabilities.operations.iter().any(|known| known == verb);
                // The newer events API serves the same objects under different field names.
                if !does("list") || !does("watch") || resource.group == "events.k8s.io" {
                    continue;
                }
                let id = KindId::new(&resource.group, &resource.version, &resource.plural);
                let namespaced = capabilities.scope == Scope::Namespaced;
                kinds.insert(id.clone(), project::kind(id, &resource.kind, namespaced));
            }
        }
        let kinds: Arc<[Kind]> = kinds.into_values().collect();
        *self.kinds.lock() = Some(kinds.clone());
        self.printers.lock().clear();
        Ok(kinds)
    }

    pub async fn kind(&self, id: &KindId) -> Result<Kind, ServiceError> {
        let kinds = self.kinds().await?;
        let same = |kind: &&Kind| kind.id.group == id.group && kind.id.plural == id.plural;
        // Prefer the exact version, but a cluster upgrade may have moved it.
        let found = kinds
            .iter()
            .find(|kind| kind.id == *id)
            .or_else(|| kinds.iter().find(same));
        found.cloned().ok_or_else(|| {
            ServiceError::new(
                ErrorKind::NotFound,
                format!("This cluster has no {}", id.plural),
            )
        })
    }

    pub async fn projector(&self, id: &KindId) -> Result<Projector, ServiceError> {
        let kind = self.kind(id).await?;
        let printer = match kind.custom {
            true => self.printer_columns(&kind.id).await,
            false => Arc::default(),
        };
        Ok(Projector {
            context: self.context.clone(),
            kind,
            printer: printer.to_vec(),
        })
    }

    async fn printer_columns(&self, id: &KindId) -> Arc<[PrinterColumn]> {
        let key = (id.group.clone(), id.plural.clone());
        if let Some(columns) = self.printers.lock().get(&key) {
            return columns.clone();
        }
        let definition = Kind {
            id: KindId::new("apiextensions.k8s.io", "v1", "customresourcedefinitions"),
            name: "CustomResourceDefinition".into(),
            namespaced: false,
            custom: false,
        };
        let Ok(api) = self.api(&definition, "").await else {
            return Arc::default();
        };
        let definition = match api.get(&format!("{}.{}", id.plural, id.group)).await {
            Ok(definition) => definition,
            // Without permission to read definitions the table just has fewer columns. That is
            // remembered until the next discovery, rather than asked again for every table.
            Err(kube::Error::Api(_)) => {
                self.printers.lock().insert(key, Arc::default());
                return Arc::default();
            }
            // The connection may come back, so the next table asks again.
            Err(_) => return Arc::default(),
        };
        let version = definition.data["spec"]["versions"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|version| version["name"] == *id.version);
        let columns: Arc<[PrinterColumn]> = version
            .and_then(|version| version["additionalPrinterColumns"].as_array())
            .into_iter()
            .flatten()
            .filter(|column| column["priority"].as_i64().unwrap_or(0) == 0)
            .filter(|column| column["jsonPath"] != ".metadata.creationTimestamp")
            .map(|column| PrinterColumn {
                column: Column {
                    name: column["name"].as_str().unwrap_or_default().into(),
                    numeric: matches!(column["type"].as_str(), Some("integer" | "number")),
                },
                path: column["jsonPath"].as_str().unwrap_or_default().into(),
                is_date: column["type"] == "date",
            })
            .collect();
        self.printers.lock().insert(key, columns.clone());
        columns
    }

    /// The part of the cluster's OpenAPI document that describes one kind.
    pub async fn schema(&self, id: &KindId) -> Result<Arc<Value>, ServiceError> {
        let kind = self.kind(id).await?;
        if let Some(schema) = self.schemas.lock().get(&kind.id) {
            return Ok(schema.clone());
        }
        let path = match &*kind.id.group {
            "" => format!("/openapi/v3/api/{}", kind.id.version),
            group => format!("/openapi/v3/apis/{group}/{}", kind.id.version),
        };
        let document = self.openapi_document(path).await?;
        // Reading a document of several megabytes would hold up other requests on this thread.
        let extracted = tokio::task::spawn_blocking({
            let kind = kind.clone();
            move || extract_schema(&document, &kind)
        });
        let schema = extracted.await.ok().flatten().ok_or_else(|| {
            let message = format!("The cluster has no schema for {}", kind.name);
            ServiceError::new(ErrorKind::NotFound, message)
        })?;
        let schema = Arc::new(schema);
        self.schemas.lock().insert(kind.id, schema.clone());
        Ok(schema)
    }

    pub async fn get(&self, path: &str) -> Result<Value, ServiceError> {
        let request = http::Request::get(path)
            .header(http::header::ACCEPT, "application/json")
            .body(Vec::new())
            .map_err(|error| ServiceError::new(ErrorKind::Other, error.to_string()))?;
        self.client()
            .await?
            .request(request)
            .await
            .map_err(|cause| error(&cause))
    }

    /// Sends any request, with a JSON body; a PATCH is a JSON merge patch.
    pub async fn send(
        &self,
        method: http::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, ServiceError> {
        let content_type = match method {
            http::Method::PATCH => "application/merge-patch+json",
            _ => "application/json",
        };
        let body = match body {
            Some(body) => serde_json::to_vec(&body)
                .map_err(|error| ServiceError::new(ErrorKind::Invalid, error.to_string()))?,
            None => Vec::new(),
        };
        let request = http::Request::builder()
            .method(method)
            .uri(path)
            .header(http::header::ACCEPT, "application/json")
            .header(http::header::CONTENT_TYPE, content_type)
            .body(body)
            .map_err(|error| ServiceError::new(ErrorKind::Invalid, error.to_string()))?;
        self.client()
            .await?
            .request(request)
            .await
            .map_err(|cause| error(&cause))
    }

    /// An OpenAPI document as text, kept for the next kind from the same API group.
    async fn openapi_document(&self, path: String) -> Result<Arc<str>, ServiceError> {
        if let Some((fetched, document)) = &*self.document.lock()
            && *fetched == path
        {
            return Ok(document.clone());
        }
        let document: Arc<str> = self.get_text(&path).await?.into();
        *self.document.lock() = Some((path, document.clone()));
        Ok(document)
    }

    /// The body as it came, for documents too large to turn into values whole.
    async fn get_text(&self, path: &str) -> Result<String, ServiceError> {
        let request = http::Request::get(path)
            .header(http::header::ACCEPT, "application/json")
            .body(Vec::new())
            .map_err(|error| ServiceError::new(ErrorKind::Other, error.to_string()))?;
        self.client()
            .await?
            .request_text(request)
            .await
            .map_err(|cause| error(&cause))
    }

    /// The pods an object runs, whichever way it keeps track of them.
    pub async fn pods_of(
        &self,
        object: &services_api::ObjectRef,
    ) -> Result<Vec<DynamicObject>, ServiceError> {
        Ok(self.pods_and_selector(object).await?.0)
    }

    /// The pods an object runs, and the label selector that found them, for asking other APIs
    /// about the same pods. A pod has no selector: it is just itself.
    pub async fn pods_and_selector(
        &self,
        object: &services_api::ObjectRef,
    ) -> Result<(Vec<DynamicObject>, Option<String>), ServiceError> {
        let pods = KindId::new("", "v1", "pods");
        let pod_kind = project::kind(pods, "Pod", true);
        let api = self.api(&pod_kind, &object.namespace).await?;
        if object.kind.is("", "pods") {
            let pod = api.get(&object.name).await.map_err(|cause| error(&cause))?;
            return Ok((vec![pod], None));
        }
        let owner = self
            .api(&self.kind(&object.kind).await?, &object.namespace)
            .await?;
        let owner = owner
            .get(&object.name)
            .await
            .map_err(|cause| error(&cause))?;
        let selector = if object.kind.is("batch", "cronjobs") {
            let jobs = project::kind(KindId::new("batch", "v1", "jobs"), "Job", true);
            let jobs = self.api(&jobs, &object.namespace).await?;
            // Its jobs carry the labels of its template, which narrows the list when it has
            // some. Only their names and owners are needed, not the whole jobs.
            let template = project::labels_selector(&owner.data["spec"]["jobTemplate"]);
            let params = match &template {
                Some(labels) => ListParams::default().labels(labels),
                None => ListParams::default(),
            };
            let jobs = jobs
                .list_metadata(&params)
                .await
                .map_err(|cause| error(&cause))?;
            let uid = owner.metadata.uid.unwrap_or_default();
            let names: Vec<_> = jobs
                .items
                .into_iter()
                .filter(|job| {
                    job.metadata
                        .owner_references
                        .iter()
                        .flatten()
                        .any(|owner| owner.uid == uid)
                })
                .filter_map(|job| job.metadata.name)
                .collect();
            (!names.is_empty()).then(|| format!("job-name in ({})", names.join(",")))
        } else {
            project::pod_selector(&object.kind, &owner.data)
        };
        let Some(selector) = selector else {
            return Ok((Vec::new(), None));
        };
        let found = api.list(&ListParams::default().labels(&selector)).await;
        Ok((found.map_err(|cause| error(&cause))?.items, Some(selector)))
    }
}

/// Keeps only the definitions a kind refers to. The whole document can be megabytes, so the
/// rest is never turned into values: as values it would take ten times as much.
fn extract_schema(document: &str, kind: &Kind) -> Option<Value> {
    #[derive(serde::Deserialize)]
    struct Document<'a> {
        #[serde(borrow)]
        components: Components<'a>,
    }
    #[derive(serde::Deserialize)]
    struct Components<'a> {
        #[serde(borrow)]
        schemas: BTreeMap<String, &'a RawValue>,
    }
    #[derive(serde::Deserialize)]
    struct Kinds {
        #[serde(rename = "x-kubernetes-group-version-kind", default)]
        kinds: Vec<GroupVersionKind>,
    }
    #[derive(serde::Deserialize)]
    struct GroupVersionKind {
        group: String,
        version: String,
        kind: String,
    }

    let schemas = serde_json::from_str::<Document>(document)
        .ok()?
        .components
        .schemas;
    let root = schemas.iter().find_map(|(name, schema)| {
        // Only the definitions of whole kinds name one, near their start.
        if !schema.get().contains("x-kubernetes-group-version-kind") {
            return None;
        }
        let kinds = serde_json::from_str::<Kinds>(schema.get()).ok()?.kinds;
        kinds
            .iter()
            .any(|known| {
                known.group == *kind.id.group
                    && known.version == *kind.id.version
                    && known.kind == *kind.name
            })
            .then(|| name.clone())
    })?;
    let mut wanted = vec![root.clone()];
    let mut kept = serde_json::Map::new();
    while let Some(name) = wanted.pop() {
        if kept.contains_key(&name) {
            continue;
        }
        let Some(schema) = schemas.get(&name) else {
            continue;
        };
        let schema: Value = serde_json::from_str(schema.get()).ok()?;
        references(&schema, &mut wanted);
        kept.insert(name, schema);
    }
    kept.sort_keys();
    Some(serde_json::json!({
        "$ref": format!("#/components/schemas/{root}"),
        "components": { "schemas": kept },
    }))
}

fn references(schema: &Value, found: &mut Vec<String>) {
    match schema {
        Value::Object(fields) => {
            for (name, value) in fields {
                match value
                    .as_str()
                    .and_then(|text| text.strip_prefix("#/components/schemas/"))
                {
                    Some(target) if name == "$ref" => found.push(target.into()),
                    _ => references(value, found),
                }
            }
        }
        Value::Array(items) => items.iter().for_each(|item| references(item, found)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sign_in_helpers_leave_the_sandbox() {
        let mut helper: ExecConfig = serde_json::from_value(json!({
            "command": "aws", "args": ["eks", "get-token"],
            "env": [{"name": "AWS_PROFILE", "value": "shop"}],
        }))
        .unwrap();
        run_outside_sandbox(&mut helper, Some("/opt/bin:/bin".into()));
        assert_eq!(helper.command.as_deref(), Some("sh"));
        let arguments = helper.args.unwrap();
        assert!(arguments[1].starts_with("exec flatpak-spawn --host "));
        assert_eq!(
            arguments[3..],
            [
                "--env=PATH=/opt/bin:/bin",
                "--env=AWS_PROFILE=shop",
                "aws",
                "eks",
                "get-token"
            ]
        );
    }

    #[test]
    fn keeps_only_the_schemas_a_kind_uses() {
        let document = json!({"components": {"schemas": {
            "Web": {"x-kubernetes-group-version-kind": [{"group": "shop.example.com", "version": "v1", "kind": "Web"}],
                "properties": {"spec": {"allOf": [{"$ref": "#/components/schemas/Spec"}]}}},
            "Spec": {"properties": {"next": {"$ref": "#/components/schemas/Spec"}}},
            "Other": {}
        }}});
        let kind = project::kind(KindId::new("shop.example.com", "v1", "webs"), "Web", true);
        let schema = extract_schema(&document.to_string(), &kind).unwrap();
        assert_eq!(schema["$ref"], "#/components/schemas/Web");
        let names: Vec<_> = schema["components"]["schemas"]
            .as_object()
            .unwrap()
            .keys()
            .collect();
        assert_eq!(names, ["Spec", "Web"]);
    }
}
