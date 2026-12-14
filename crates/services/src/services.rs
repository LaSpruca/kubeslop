//! The backend: everything that talks to Kubernetes. Credentials never leave it.

mod cluster;
mod json_path;
mod project;
mod streams;
mod watch;

use std::{
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use futures::{FutureExt as _, Stream, future::BoxFuture};
use kube::{
    api::{DeleteParams, DynamicObject, Patch, PatchParams},
    config::Kubeconfig,
};
use parking_lot::{Mutex, RwLock};
use serde_json::{Value, json};
use services_api::{
    Capabilities, ContextId, ContextInfo, ErrorKind, Event, EventStream, ObjectDetail, ObjectRef,
    Request, Response, ServiceError, Services, Topic,
};
use tokio::{
    runtime::Handle,
    sync::mpsc,
    task::{AbortHandle, JoinHandle},
};

use cluster::{Cluster, Source, error};
use streams::{Recordings, ShellInput, Shells};
use watch::Lists;

/// A user to act as, with the cluster deciding what they may do.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Identity {
    pub user: String,
    pub groups: Vec<String>,
}

#[derive(Clone)]
pub struct KubeServices {
    runtime: Handle,
    capabilities: Capabilities,
    files: Arc<Mutex<Vec<PathBuf>>>,
    contexts: Arc<RwLock<Vec<KnownContext>>>,
    lists: Lists,
    shells: Shells,
    recordings: Recordings,
}

struct KnownContext {
    info: ContextInfo,
    cluster: Arc<Cluster>,
}

impl KubeServices {
    /// Every context of the user's kubeconfig files, which are only ever read.
    pub fn from_kubeconfig(files: Vec<PathBuf>, runtime: Handle) -> Self {
        let services = Self::new(
            Capabilities {
                edit: true,
                shell: true,
            },
            runtime,
        );
        *services.files.lock() = files;
        services
    }

    /// The cluster this process runs in.
    pub fn in_cluster(
        name: &str,
        identity: Option<Identity>,
        capabilities: Capabilities,
        runtime: Handle,
    ) -> Self {
        let services = Self::new(capabilities, runtime);
        let id = ContextId::from(name);
        services.contexts.write().push(KnownContext {
            info: ContextInfo {
                id: id.clone(),
                cluster: name.into(),
                server: "https://kubernetes.default.svc".into(),
                source: String::new(),
            },
            cluster: Arc::new(Cluster::new(id, Source::InCluster { identity })),
        });
        services
    }

    fn new(capabilities: Capabilities, runtime: Handle) -> Self {
        Self {
            runtime,
            capabilities,
            files: Arc::default(),
            contexts: Arc::default(),
            lists: Arc::default(),
            shells: Arc::default(),
            recordings: Arc::default(),
        }
    }

    pub fn with_capabilities(self, capabilities: Capabilities) -> Self {
        Self {
            capabilities,
            ..self
        }
    }

    /// Adds files to read from, after checking that they can be.
    pub fn add_kubeconfigs(&self, paths: Vec<PathBuf>) -> Result<(), ServiceError> {
        for path in &paths {
            read_kubeconfig(path)?;
        }
        let mut files = self.files.lock();
        for path in paths {
            if !files.contains(&path) {
                files.push(path);
            }
        }
        Ok(())
    }

    /// Reads the files again, keeping the connections of contexts that stayed the same.
    fn reload(&self) -> Result<(), ServiceError> {
        let files = self.files.lock().clone();
        if files.is_empty() {
            return Ok(());
        }
        let mut found: Vec<KnownContext> = Vec::new();
        let mut failure = None;
        for path in files {
            if !path.exists() {
                continue;
            }
            let config = match read_kubeconfig(&path) {
                Ok(config) => Arc::new(config),
                Err(error) => {
                    log::warn!("{}", error.message);
                    failure = Some(error);
                    continue;
                }
            };
            for context in &config.contexts {
                let Some(details) = &context.context else {
                    continue;
                };
                let id = ContextId::from(context.name.as_str());
                // As kubectl does it: the first file to name a context wins.
                if found.iter().any(|known| known.info.id == id) {
                    continue;
                }
                let server = config
                    .clusters
                    .iter()
                    .find(|cluster| cluster.name == details.cluster)
                    .and_then(|cluster| cluster.cluster.as_ref()?.server.clone());
                let source = Source::Kubeconfig {
                    config: config.clone(),
                    context: context.name.clone(),
                };
                found.push(KnownContext {
                    info: ContextInfo {
                        id: id.clone(),
                        cluster: details.cluster.clone(),
                        server: server.unwrap_or_default(),
                        source: path.display().to_string(),
                    },
                    cluster: Arc::new(Cluster::new(id, source)),
                });
            }
        }
        if let Some(error) = failure.filter(|_| found.is_empty()) {
            return Err(error);
        }
        let mut contexts = self.contexts.write();
        for context in &mut found {
            if let Some(known) = contexts.iter().find(|known| {
                known.info == context.info && known.cluster.same_access(&context.cluster)
            }) {
                context.cluster = known.cluster.clone();
            }
        }
        *contexts = found;
        Ok(())
    }

    fn cluster(&self, context: &ContextId) -> Result<Arc<Cluster>, ServiceError> {
        if let Some(cluster) = self.known_cluster(context) {
            return Ok(cluster);
        }
        // A browser that reconnects to a restarted server picks up where it was, without
        // listing the contexts first.
        self.reload()?;
        self.known_cluster(context).ok_or_else(|| {
            ServiceError::new(
                ErrorKind::NotFound,
                format!("There is no context called {context}"),
            )
        })
    }

    fn known_cluster(&self, context: &ContextId) -> Option<Arc<Cluster>> {
        let contexts = self.contexts.read();
        contexts
            .iter()
            .find(|known| known.info.id == *context)
            .map(|known| known.cluster.clone())
    }

    async fn answer(self, request: Request) -> Result<Response, ServiceError> {
        let changes = matches!(
            request,
            Request::Apply { .. }
                | Request::Delete { .. }
                | Request::Scale { .. }
                | Request::Restart { .. }
                | Request::SetSuspended { .. }
                | Request::SetCordoned { .. }
        );
        if changes && !self.capabilities.edit {
            return Err(ServiceError::new(
                ErrorKind::Forbidden,
                "Changes are turned off here",
            ));
        }
        match request {
            Request::Capabilities => Ok(Response::Capabilities(self.capabilities)),
            Request::ListContexts => {
                let services = self.clone();
                join(self.runtime.spawn_blocking(move || services.reload())).await?;
                let contexts = self.contexts.read();
                Ok(Response::Contexts(
                    contexts.iter().map(|known| known.info.clone()).collect(),
                ))
            }
            Request::Discover { context } => Ok(Response::Kinds(
                self.cluster(&context)?.discover().await?.to_vec(),
            )),
            Request::GetObject { object } => Ok(Response::Object(Box::new(
                get(&*self.cluster(&object.context)?, &object).await?,
            ))),
            Request::Schema { context, kind } => {
                let schema = self.cluster(&context)?.schema(&kind).await?;
                Ok(Response::Schema(Value::clone(&schema)))
            }
            Request::Apply {
                object,
                manifest,
                resource_version,
                dry_run,
            } => {
                let cluster = self.cluster(&object.context)?;
                let applied =
                    apply(&cluster, &object, &manifest, &resource_version, dry_run).await?;
                Ok(Response::Applied(Box::new(applied)))
            }
            Request::Delete { object } => {
                let cluster = self.cluster(&object.context)?;
                let api = cluster
                    .api(&cluster.kind(&object.kind).await?, &object.namespace)
                    .await?;
                let parameters = DeleteParams::background();
                api.delete(&object.name, &parameters)
                    .await
                    .map_err(|cause| error(&cause))?;
                Ok(Response::Done)
            }
            Request::Scale { object, replicas } => {
                let cluster = self.cluster(&object.context)?;
                let api = cluster
                    .api(&cluster.kind(&object.kind).await?, &object.namespace)
                    .await?;
                let patch = Patch::Merge(json!({ "spec": { "replicas": replicas } }));
                api.patch_scale(&object.name, &PatchParams::default(), &patch)
                    .await
                    .map_err(|cause| error(&cause))?;
                Ok(Response::Done)
            }
            Request::Restart { object } => {
                let now = jiff::Timestamp::now().to_string();
                // The annotation kubectl uses, so that its history reads the same.
                let annotations = json!({ "kubectl.kubernetes.io/restartedAt": now });
                let template = json!({ "metadata": { "annotations": annotations } });
                self.patch(&object, json!({ "spec": { "template": template } }))
                    .await
            }
            Request::SetSuspended { object, suspended } => {
                self.patch(&object, json!({ "spec": { "suspend": suspended } }))
                    .await
            }
            Request::SetCordoned { object, cordoned } => {
                self.patch(&object, json!({ "spec": { "unschedulable": cordoned } }))
                    .await
            }
            Request::ShellInput { session, data } => {
                self.shell_input(&session, ShellInput::Data(data)).await
            }
            Request::ShellResize {
                session,
                columns,
                rows,
            } => {
                self.shell_input(&session, ShellInput::Resize { columns, rows })
                    .await
            }
        }
    }

    async fn patch(&self, object: &ObjectRef, patch: Value) -> Result<Response, ServiceError> {
        let cluster = self.cluster(&object.context)?;
        let api = cluster
            .api(&cluster.kind(&object.kind).await?, &object.namespace)
            .await?;
        api.patch(&object.name, &PatchParams::default(), &Patch::Merge(patch))
            .await
            .map_err(|cause| error(&cause))?;
        Ok(Response::Done)
    }

    async fn shell_input(
        &self,
        session: &str,
        input: ShellInput,
    ) -> Result<Response, ServiceError> {
        let sender = self.shells.lock().get(session).cloned();
        let ended = || ServiceError::new(ErrorKind::NotFound, "That shell has ended");
        sender
            .ok_or_else(ended)?
            .send(input)
            .await
            .map_err(|_| ended())?;
        Ok(Response::Done)
    }

    /// Runs `task` for as long as somebody holds the stream.
    fn stream<F: Future<Output = ()> + Send + 'static>(
        &self,
        task: impl FnOnce(mpsc::Sender<Event>) -> F,
    ) -> EventStream {
        let (sender, events) = mpsc::channel(64);
        let task = self.runtime.spawn(task(sender)).abort_handle();
        Box::pin(Subscription {
            events,
            _task: AbortOnDrop(task),
        })
    }
}

async fn join<T>(task: JoinHandle<Result<T, ServiceError>>) -> Result<T, ServiceError> {
    task.await.unwrap_or_else(|error| {
        log::error!("a request stopped unexpectedly: {error}");
        Err(ServiceError::new(
            ErrorKind::Other,
            "The backend failed to answer",
        ))
    })
}

fn read_kubeconfig(path: &Path) -> Result<Kubeconfig, ServiceError> {
    Kubeconfig::read_from(path).map_err(|error| {
        ServiceError::new(ErrorKind::Invalid, format!("{}: {error}", path.display()))
    })
}

async fn get(cluster: &Cluster, object: &ObjectRef) -> Result<ObjectDetail, ServiceError> {
    let projector = cluster.projector(&object.kind).await?;
    let api = cluster.api(&projector.kind, &object.namespace).await?;
    let found = api.get(&object.name).await.map_err(|cause| error(&cause))?;
    let value = watch::to_value(found, &projector.kind);
    Ok(projector.detail(&value, &cluster.kinds().await?))
}

async fn apply(
    cluster: &Cluster,
    object: &ObjectRef,
    manifest: &str,
    resource_version: &str,
    dry_run: bool,
) -> Result<ObjectDetail, ServiceError> {
    let invalid = |message: String| ServiceError::new(ErrorKind::Invalid, message);
    let mut edited: Value =
        serde_yaml::from_str(manifest).map_err(|error| invalid(error.to_string()))?;
    let projector = cluster.projector(&object.kind).await?;
    let api = cluster.api(&projector.kind, &object.namespace).await?;
    let live = api.get(&object.name).await.map_err(|cause| error(&cause))?;
    let live = watch::to_value(live, &projector.kind);
    project::restore_hidden(&mut edited, &live).map_err(invalid)?;
    // Not the live version: the API server refuses the write if anything came in between.
    edited["metadata"]["resourceVersion"] = resource_version.into();

    let mut url = format!(
        "{}/{}?fieldManager=kubeslop&fieldValidation=Strict",
        api.resource_url(),
        object.name
    );
    if dry_run {
        url += "&dryRun=All";
    }
    let body = serde_json::to_vec(&edited).map_err(|error| invalid(error.to_string()))?;
    let request = http::Request::put(url)
        .header(http::header::CONTENT_TYPE, "application/json")
        .body(body)
        .map_err(|error| invalid(error.to_string()))?;
    let saved: DynamicObject = cluster
        .client()
        .await?
        .request(request)
        .await
        .map_err(|cause| error(&cause))?;
    let saved = watch::to_value(saved, &projector.kind);
    Ok(projector.detail(&saved, &cluster.kinds().await?))
}

impl Services for KubeServices {
    fn request(&self, request: Request) -> BoxFuture<'static, Result<Response, ServiceError>> {
        // Spawned so that a caller on any executor gets an answer, and so that giving up on
        // the answer doesn't stop a change halfway.
        join(self.runtime.spawn(self.clone().answer(request))).boxed()
    }

    fn subscribe(&self, topic: Topic) -> EventStream {
        let context = match &topic {
            Topic::Connection { context } | Topic::Shell { context, .. } => context,
            Topic::Resources(query) => &query.context,
            Topic::Object { object } | Topic::Metrics { object } => &object.context,
            Topic::Logs(query) => &query.object.context,
        };
        let cluster = match self.cluster(context) {
            Ok(cluster) => cluster,
            Err(error) => {
                let event = match topic {
                    Topic::Connection { .. } => {
                        Event::Connection(services_api::Connection::Error(error.message))
                    }
                    _ => Event::Failed(error),
                };
                return Box::pin(futures::stream::iter([event]));
            }
        };
        match topic {
            Topic::Connection { .. } => {
                self.stream(|events| async move { cluster.monitor(events).await })
            }
            Topic::Resources(query) => {
                let lists = self.lists.clone();
                self.stream(|events| watch::subscribe(lists, cluster, query, events))
            }
            Topic::Object { object } => {
                self.stream(|events| watch::object(cluster, object, events))
            }
            Topic::Logs(query) => self.stream(|events| streams::logs(cluster, query, events)),
            Topic::Metrics { object } => {
                let recordings = self.recordings.clone();
                self.stream(|events| streams::metrics(recordings, cluster, object, events))
            }
            Topic::Shell { .. } if !self.capabilities.shell => {
                let error = ServiceError::new(ErrorKind::Forbidden, "Shells are turned off here");
                Box::pin(futures::stream::iter([Event::Failed(error)]))
            }
            Topic::Shell {
                session,
                namespace,
                pod,
                container,
                ..
            } => {
                let (sender, input) = mpsc::channel(256);
                let open = OpenShell {
                    session: session.clone(),
                    shells: self.shells.clone(),
                };
                self.shells.lock().insert(session, sender);
                self.stream(|events| async move {
                    let _open = open;
                    streams::shell(cluster, namespace, pod, container, input, events).await
                })
            }
        }
    }
}

struct OpenShell {
    session: String,
    shells: Shells,
}

impl Drop for OpenShell {
    fn drop(&mut self) {
        self.shells.lock().remove(&self.session);
    }
}

struct AbortOnDrop(AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct Subscription {
    events: mpsc::Receiver<Event>,
    _task: AbortOnDrop,
}

impl Stream for Subscription {
    type Item = Event;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Event>> {
        self.events.poll_recv(cx)
    }
}
