//! The backend: everything that talks to Kubernetes. Credentials never leave it.

mod actions;
mod authenticator;
mod cluster;
pub mod extensions;
mod forwards;
mod helm;
mod json_path;
mod node_shell;
mod outbound;
mod project;
pub mod prometheus;
mod streams;
#[cfg(feature = "wasm")]
pub mod wasm;
mod watch;

use std::{
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::{Duration, SystemTime},
};

use futures::{FutureExt as _, Stream, future::BoxFuture, stream::BoxStream};
use kube::{
    api::{DeleteParams, DynamicObject, Patch, PatchParams},
    config::Kubeconfig,
};
use parking_lot::{Mutex, RwLock};
use serde_json::{Value, json};
use services_api::{
    Capabilities, ContextId, ContextInfo, ErrorKind, Event, EventStream, KindId, ObjectDetail,
    ObjectRef, Request, Response, ServiceError, Services, Topic,
};
use tokio::{
    runtime::Handle,
    sync::mpsc,
    task::{AbortHandle, JoinHandle},
    time::sleep,
};

pub use authenticator::Authenticator;
use cluster::Source;
pub use cluster::{Cluster, HOST_PATH, connect, error};
pub use extensions::{Extensions, Loaded};
use forwards::Forwards;
pub use helm::Helm;
pub use kubeslop_extension;
pub use prometheus::{MetricsSource, UsageSource};
use streams::{Heard, ShellInput, Shells};

const CHECK_FILES_EVERY: Duration = Duration::from_secs(1);
/// kubectl empties the file before writing it, so one that just changed may not be complete.
const SETTLE: Duration = Duration::from_millis(250);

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
    shells: Shells,
    forwards: Forwards,
    /// Where usage history is looked for, in order. Prometheus is always last.
    metrics_sources: Arc<[Arc<dyn MetricsSource>]>,
    extensions: Extensions,
    manager: Option<Arc<dyn extensions::Manager>>,
}

#[derive(Clone)]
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
                port_forward: true,
                install_extensions: false,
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
            shells: Arc::default(),
            forwards: Forwards::default(),
            metrics_sources: Arc::new([Arc::new(prometheus::FindPrometheus) as _]),
            extensions: Extensions::default(),
            manager: None,
        }
    }

    pub fn with_capabilities(self, capabilities: Capabilities) -> Self {
        Self {
            capabilities,
            ..self
        }
    }

    /// Looks for usage history in `source` too, before the sources added earlier and before
    /// Prometheus.
    pub fn with_metrics_source(self, source: impl MetricsSource) -> Self {
        let mut sources: Vec<Arc<dyn MetricsSource>> = vec![Arc::new(source)];
        sources.extend(self.metrics_sources.iter().cloned());
        Self {
            metrics_sources: sources.into(),
            ..self
        }
    }

    /// Calls on these extensions, which may change while it runs.
    pub fn with_extensions(self, extensions: Extensions) -> Self {
        Self { extensions, ..self }
    }

    /// Offers the stores' extensions, installed through `manager`.
    pub fn with_manager(self, manager: Arc<dyn extensions::Manager>) -> Self {
        Self {
            manager: Some(manager),
            ..self
        }
    }

    pub fn extensions(&self) -> &Extensions {
        &self.extensions
    }

    /// Whether Helm releases are shown: Helm is an extension, built in and installed unless
    /// it was taken away.
    fn helm(&self) -> bool {
        self.extensions
            .current()
            .iter()
            .any(|loaded| loaded.info.id == services_api::HELM_EXTENSION)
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

    /// Reads the files again each time one of them is written, and says how that went. The
    /// contexts have changed by then; what is open has moved to the new connections.
    ///
    /// Looking at the files now and then, unlike being told by the system, also works for links,
    /// for files on a network and for files that don't exist yet.
    pub fn kubeconfig_changes(&self) -> BoxStream<'static, Result<(), ServiceError>> {
        let services = self.clone();
        let mut known = stamps(self.files.lock().clone());
        let (sender, changes) = mpsc::channel(1);
        let task = self.runtime.spawn(async move {
            loop {
                sleep(CHECK_FILES_EVERY).await;
                let mut found = services.file_stamps().await;
                if found == known {
                    continue;
                }
                loop {
                    sleep(SETTLE).await;
                    let latest = services.file_stamps().await;
                    if latest == found {
                        break;
                    }
                    found = latest;
                }
                known = found;
                let services = services.clone();
                let read = tokio::task::spawn_blocking(move || services.read_files());
                let result = match read.await {
                    Ok(Some(error)) => Err(error),
                    Ok(None) => Ok(()),
                    Err(error) => {
                        log::error!("reading kubeconfig stopped unexpectedly: {error}");
                        continue;
                    }
                };
                if sender.send(result).await.is_err() {
                    return;
                }
            }
        });
        Box::pin(Subscription {
            events: changes,
            _task: AbortOnDrop(task.abort_handle()),
        })
    }

    async fn file_stamps(&self) -> Vec<(PathBuf, Option<Stamp>)> {
        let files = self.files.lock().clone();
        // A file on a network that stopped answering must not hold up everything else.
        let stamps = tokio::task::spawn_blocking(move || stamps(files));
        stamps.await.unwrap_or_default()
    }

    fn reload(&self) -> Result<(), ServiceError> {
        match self.read_files() {
            Some(error) if self.contexts.read().is_empty() => Err(error),
            _ => Ok(()),
        }
    }

    /// Reads the files again, keeping the connections of contexts that stayed the same. Returns
    /// what was wrong with a file that can't be read, whose contexts stay as they were.
    fn read_files(&self) -> Option<ServiceError> {
        // Held to the end, so that an older reading can't overwrite a newer one.
        let files = self.files.lock();
        if files.is_empty() {
            return None;
        }
        let mut found: Vec<KnownContext> = Vec::new();
        let mut failure = None;
        for path in files.iter() {
            if !path.exists() {
                continue;
            }
            let config = match read_kubeconfig(path) {
                Ok(config) => Arc::new(config),
                Err(error) => {
                    log::warn!("{}", error.message);
                    failure = Some(error);
                    let source = path.display().to_string();
                    for known in self.contexts.read().iter() {
                        if known.info.source == source
                            && !found.iter().any(|other| other.info.id == known.info.id)
                        {
                            found.push(known.clone());
                        }
                    }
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
        let mut contexts = self.contexts.write();
        for context in &mut found {
            let Some(known) = contexts
                .iter()
                .find(|known| known.info.id == context.info.id)
            else {
                continue;
            };
            if known.cluster.same_access(&context.cluster) {
                context.cluster = known.cluster.clone();
            } else {
                known.cluster.replace_with(context.cluster.clone());
            }
        }
        *contexts = found;
        failure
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
                | Request::Create { .. }
                | Request::Delete { .. }
                | Request::Scale { .. }
                | Request::Restart { .. }
                | Request::SetSuspended { .. }
                | Request::SetCordoned { .. }
                | Request::Trigger { .. }
                | Request::Drain { .. }
                | Request::HelmRollback { .. }
                | Request::HelmUninstall { .. }
        );
        if changes && !self.capabilities.edit {
            return Err(ServiceError::new(
                ErrorKind::Forbidden,
                "Changes are turned off here",
            ));
        }
        match request {
            Request::Capabilities => Ok(Response::Capabilities(Capabilities {
                install_extensions: self
                    .manager
                    .as_ref()
                    .is_some_and(|manager| manager.installs()),
                ..self.capabilities
            })),
            Request::ExtensionStore => match &self.manager {
                Some(manager) => Ok(Response::Listings(manager.listings().await?)),
                None => Ok(Response::Listings(Vec::new())),
            },
            Request::InstallExtension { store, id, version } => {
                let manager = self.manager.as_ref().ok_or_else(no_stores)?;
                Ok(Response::Installed(
                    manager.install(store, id, version).await?,
                ))
            }
            Request::UninstallExtension { id } => {
                let manager = self.manager.as_ref().ok_or_else(no_stores)?;
                manager.uninstall(id).await?;
                Ok(Response::Done)
            }
            Request::Extension(call) => {
                let loaded = self.extensions.find(&call.extension)?;
                let cluster = self.cluster(&call.context)?;
                let answer = extensions::call(
                    loaded,
                    cluster,
                    call,
                    self.runtime.clone(),
                    self.capabilities.edit,
                )
                .await?;
                Ok(Response::Extension(Box::new(answer)))
            }
            Request::ListContexts => {
                let services = self.clone();
                join(self.runtime.spawn_blocking(move || services.reload())).await?;
                let contexts = self.contexts.read();
                Ok(Response::Contexts(
                    contexts.iter().map(|known| known.info.clone()).collect(),
                ))
            }
            Request::Discover { context } => {
                let mut kinds = self.cluster(&context)?.discover().await?.to_vec();
                // Helm keeps its releases in Secrets. Listed whether or not the Helm extension
                // is loaded, so the interface can show them as soon as it is.
                if kinds.iter().any(|kind| kind.id.is("", "secrets")) {
                    kinds.push(helm::kind());
                }
                Ok(Response::Kinds(kinds))
            }
            Request::HelmRollback { .. }
            | Request::HelmUninstall { .. }
            | Request::HelmRelease { .. }
                if !self.helm() =>
            {
                Err(no_helm())
            }
            Request::HelmRollback { object, revision } => {
                let cluster = self.cluster(&object.context)?;
                helm::change(&cluster, &object, helm::Change::Rollback(revision)).await?;
                Ok(Response::Done)
            }
            Request::HelmUninstall { object } => {
                let cluster = self.cluster(&object.context)?;
                helm::change(&cluster, &object, helm::Change::Uninstall).await?;
                Ok(Response::Done)
            }
            Request::HelmRelease { object } => Ok(Response::HelmRelease(Box::new(
                helm::release(&*self.cluster(&object.context)?, &object).await?,
            ))),
            Request::GetObject { object } => Ok(Response::Object(Box::new(
                get(&*self.cluster(&object.context)?, &object).await?,
            ))),
            Request::Schema { context, kind } => {
                let schema = self.cluster(&context)?.schema(&kind).await?;
                Ok(Response::Schema(schema))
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
            Request::Create {
                context,
                kind,
                manifest,
                dry_run,
            } => {
                let cluster = self.cluster(&context)?;
                let created = create(&cluster, &kind, &manifest, dry_run).await?;
                Ok(Response::Applied(Box::new(created)))
            }
            Request::StartPortForward(_) | Request::StopPortForward { .. }
                if !self.capabilities.port_forward =>
            {
                Err(ServiceError::new(
                    ErrorKind::Forbidden,
                    "Ports can only be forwarded by the desktop app",
                ))
            }
            Request::StartPortForward(spec) => {
                let cluster = self.cluster(&spec.target.context)?;
                let started = self.forwards.start(cluster, spec, &self.runtime).await?;
                Ok(Response::PortForward(started))
            }
            Request::StopPortForward { id } => {
                self.forwards.stop(&id)?;
                Ok(Response::Done)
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
            Request::Trigger { object } => {
                let cluster = self.cluster(&object.context)?;
                let job = actions::trigger(&cluster, &object).await?;
                Ok(Response::Applied(Box::new(job)))
            }
            Request::Drain { object } => {
                let cluster = self.cluster(&object.context)?;
                actions::drain(&cluster, &object.name).await?;
                Ok(Response::Done)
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
    /// Every forwarded port, again whenever one starts, stops or changes.
    fn port_forwards(&self) -> EventStream {
        let mut changes = self.forwards.subscribe();
        self.stream(|events| async move {
            loop {
                let list = changes.borrow_and_update().clone();
                if events.send(Event::PortForwards(list)).await.is_err()
                    || changes.changed().await.is_err()
                {
                    break;
                }
            }
        })
    }

    /// Takes input for `session` for as long as `run` lasts.
    fn open_shell<F: Future<Output = ()> + Send + 'static>(
        &self,
        session: String,
        run: impl FnOnce(mpsc::Receiver<ShellInput>, mpsc::Sender<Event>) -> F,
    ) -> EventStream {
        let (sender, input) = mpsc::channel(256);
        let open = OpenShell {
            session: session.clone(),
            shells: self.shells.clone(),
        };
        self.shells.lock().insert(session, sender);
        // An open shell outlives a change of credentials, so it stays where it is.
        self.stream(|events| {
            let run = run(input, events);
            async move {
                let _open = open;
                run.await
            }
        })
    }

    /// The extensions there are, and again whenever they change.
    fn extension_list(&self) -> EventStream {
        let mut changes = self.extensions.changes();
        self.stream(|events| async move {
            loop {
                let infos = changes
                    .borrow_and_update()
                    .iter()
                    .map(|loaded| loaded.info.clone())
                    .collect();
                if events.send(Event::Extensions(infos)).await.is_err()
                    || changes.changed().await.is_err()
                {
                    return;
                }
            }
        })
    }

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

    /// Runs `task`, starting it again whenever kubeconfig changes how to reach the cluster.
    fn stream_latest<F: Future<Output = ()> + Send + 'static>(
        &self,
        mut cluster: Arc<Cluster>,
        task: impl Fn(Arc<Cluster>, mpsc::Sender<Event>) -> F + Send + Sync + 'static,
    ) -> EventStream {
        self.stream(|events| async move {
            loop {
                let run = async {
                    task(cluster.clone(), events.clone()).await;
                    // It may have given up on credentials that are about to be fixed.
                    events.closed().await;
                };
                let successor = tokio::select! {
                    () = run => return,
                    successor = cluster.replaced() => successor,
                };
                cluster = successor;
            }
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

/// Changes whenever a file is written, replaced, created or deleted.
type Stamp = (SystemTime, u64);

fn stamps(files: Vec<PathBuf>) -> Vec<(PathBuf, Option<Stamp>)> {
    let stamp = |path: &Path| {
        let metadata = path.metadata().ok()?;
        Some((metadata.modified().ok()?, metadata.len()))
    };
    files
        .into_iter()
        .map(|path| {
            let stamp = stamp(&path);
            (path, stamp)
        })
        .collect()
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

async fn create(
    cluster: &Cluster,
    kind: &KindId,
    manifest: &str,
    dry_run: bool,
) -> Result<ObjectDetail, ServiceError> {
    let invalid = |message: String| ServiceError::new(ErrorKind::Invalid, message);
    let mut object: Value =
        serde_yaml::from_str(manifest).map_err(|error| invalid(error.to_string()))?;
    let projector = cluster.projector(kind).await?;
    let fields = object
        .as_object_mut()
        .ok_or_else(|| invalid("The manifest must be a set of fields".into()))?;
    let name = &projector.kind.name;
    match fields.get("kind").and_then(Value::as_str) {
        None => drop(fields.insert("kind".into(), name.to_string().into())),
        Some(written) if written == &**name => {}
        Some(written) => {
            return Err(invalid(format!(
                "This creates a {name}, but the manifest is for a {written}"
            )));
        }
    }
    fields
        .entry("apiVersion")
        .or_insert_with(|| kind.api_version().into());
    let namespace = object["metadata"]["namespace"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    if projector.kind.namespaced && namespace.is_empty() {
        return Err(invalid(format!("Say which namespace the {name} goes in")));
    }
    let api = cluster.api(&projector.kind, &namespace).await?;
    let mut url = format!(
        "{}?fieldManager=kubeslop&fieldValidation=Strict",
        api.resource_url()
    );
    if dry_run {
        url += "&dryRun=All";
    }
    let body = serde_json::to_vec(&object).map_err(|error| invalid(error.to_string()))?;
    let request = http::Request::post(url)
        .header(http::header::CONTENT_TYPE, "application/json")
        .body(body)
        .map_err(|error| invalid(error.to_string()))?;
    let created: DynamicObject = cluster
        .client()
        .await?
        .request(request)
        .await
        .map_err(|cause| error(&cause))?;
    let created = watch::to_value(created, &projector.kind);
    Ok(projector.detail(&created, &cluster.kinds().await?))
}

impl Services for KubeServices {
    fn request(&self, request: Request) -> BoxFuture<'static, Result<Response, ServiceError>> {
        // Spawned so that a caller on any executor gets an answer, and so that giving up on
        // the answer doesn't stop a change halfway.
        join(self.runtime.spawn(self.clone().answer(request))).boxed()
    }

    fn subscribe(&self, topic: Topic) -> EventStream {
        let context = match &topic {
            // Not one cluster's: they are forwarded from this computer, from any of them.
            Topic::PortForwards => return self.port_forwards(),
            Topic::Extensions => return self.extension_list(),
            Topic::Connection { context }
            | Topic::Shell { context, .. }
            | Topic::NodeShell { context, .. } => context,
            Topic::Resources(query) => &query.context,
            Topic::Object { object } | Topic::Metrics { object, .. } => &object.context,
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
            Topic::Connection { .. } => self.stream_latest(cluster, |cluster, events| async move {
                cluster.monitor(events).await
            }),
            Topic::Resources(query) if query.kind.is_helm_release() && !self.helm() => {
                Box::pin(futures::stream::iter([Event::Failed(no_helm())]))
            }
            Topic::Resources(query) if query.kind.is_helm_release() => self
                .stream_latest(cluster, move |cluster, events| {
                    helm::releases(cluster, query.clone(), events)
                }),
            Topic::Resources(query) => self.stream_latest(cluster, move |cluster, events| {
                watch::subscribe(cluster, query.clone(), events)
            }),
            Topic::Object { object } => self.stream_latest(cluster, move |cluster, events| {
                watch::object(cluster, object.clone(), events)
            }),
            Topic::Logs(query) => {
                let heard = Heard::default();
                self.stream_latest(cluster, move |cluster, events| {
                    streams::logs(cluster, query.clone(), heard.clone(), events)
                })
            }
            Topic::Metrics {
                object,
                range,
                prometheus,
            } => {
                let (built_in, extensions) =
                    (self.metrics_sources.clone(), self.extensions.clone());
                let runtime = self.runtime.clone();
                self.stream_latest(cluster, move |cluster, events| {
                    // Extensions first: they know where a cluster keeps its history, where
                    // looking for a Prometheus only guesses.
                    let known: Arc<[Arc<dyn MetricsSource>]> =
                        extensions::metrics_sources(&extensions.current(), &runtime)
                            .into_iter()
                            .chain(built_in.iter().cloned())
                            .collect();
                    streams::metrics(
                        cluster,
                        object.clone(),
                        range,
                        prometheus.clone(),
                        known,
                        events,
                    )
                })
            }
            Topic::PortForwards => self.port_forwards(),
            Topic::Extensions => self.extension_list(),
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
            } => self.open_shell(session, |input, events| {
                streams::shell(cluster, namespace, pod, container, input, events)
            }),
            // It makes a pod, which is a change.
            Topic::NodeShell { .. } if !(self.capabilities.shell && self.capabilities.edit) => {
                let message = "Shells on nodes are turned off here";
                let error = ServiceError::new(ErrorKind::Forbidden, message);
                Box::pin(futures::stream::iter([Event::Failed(error)]))
            }
            Topic::NodeShell {
                session,
                node,
                image,
                ..
            } => self.open_shell(session, |input, events| {
                node_shell::node_shell(cluster, node, image, input, events)
            }),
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

struct Subscription<T> {
    events: mpsc::Receiver<T>,
    _task: AbortOnDrop,
}

impl<T> Stream for Subscription<T> {
    type Item = T;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<T>> {
        self.events.poll_recv(cx)
    }
}

fn no_helm() -> ServiceError {
    ServiceError::new(
        ErrorKind::Unsupported,
        "The Helm extension isn't installed here",
    )
}

fn no_stores() -> ServiceError {
    ServiceError::new(ErrorKind::Unsupported, "Extensions aren't installed here")
}
