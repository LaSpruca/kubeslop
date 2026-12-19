//! Ports of pods made available on this computer, as `kubectl port-forward` does. A Service or a
//! workload is forwarded to one of its running pods, chosen again if that pod goes away.

use std::{collections::BTreeMap, sync::Arc};

use k8s_openapi::{
    api::core::v1::{Pod, Service},
    apimachinery::pkg::util::intstr::IntOrString,
};
use kube::{
    Api,
    api::{ListParams, ResourceExt as _},
};
use parking_lot::Mutex;
use services_api::{ErrorKind, PortForward, PortForwardSpec, ServiceError};
use tokio::{
    net::{TcpListener, TcpStream},
    runtime::Handle,
    sync::watch,
    task::AbortHandle,
};

use crate::cluster::{Cluster, error};

#[derive(Clone)]
pub struct Forwards {
    state: Arc<Mutex<State>>,
    changed: watch::Sender<Vec<PortForward>>,
}

#[derive(Default)]
struct State {
    next: u64,
    running: BTreeMap<String, Running>,
}

struct Running {
    info: PortForward,
    task: AbortHandle,
}

impl Drop for Running {
    fn drop(&mut self) {
        // Stops listening, which frees the port.
        self.task.abort();
    }
}

/// Where connections go: a pod, and the port on it.
struct Destination {
    namespace: String,
    pod: String,
    port: u16,
}

impl Default for Forwards {
    fn default() -> Self {
        Self {
            state: Arc::default(),
            changed: watch::Sender::new(Vec::new()),
        }
    }
}

impl Forwards {
    pub fn subscribe(&self) -> watch::Receiver<Vec<PortForward>> {
        self.changed.subscribe()
    }

    pub async fn start(
        &self,
        cluster: Arc<Cluster>,
        spec: PortForwardSpec,
        runtime: &Handle,
    ) -> Result<PortForward, ServiceError> {
        let destination = resolve(&cluster, &spec).await?;
        let listener = TcpListener::bind(("127.0.0.1", spec.local_port.unwrap_or(0)))
            .await
            .map_err(|cause| {
                let port = spec.local_port.unwrap_or(0);
                ServiceError::new(
                    ErrorKind::Invalid,
                    format!("Port {port} on this computer can't be used: {cause}"),
                )
            })?;
        let local_port = listener
            .local_addr()
            .map_err(|cause| ServiceError::new(ErrorKind::Other, cause.to_string()))?
            .port();
        let id = {
            let mut state = self.state.lock();
            state.next += 1;
            format!("forward-{}", state.next)
        };
        let info = PortForward {
            id: id.clone(),
            spec: spec.clone(),
            local_port,
            pod: destination.pod.clone(),
            pod_port: destination.port,
            connections: 0,
            error: None,
        };
        let task = runtime
            .spawn(
                self.clone()
                    .listen(id.clone(), cluster, spec, destination, listener),
            )
            .abort_handle();
        let running = Running {
            info: info.clone(),
            task,
        };
        self.state.lock().running.insert(id, running);
        self.publish();
        Ok(info)
    }

    pub fn stop(&self, id: &str) -> Result<(), ServiceError> {
        let removed = self.state.lock().running.remove(id);
        if removed.is_none() {
            return Err(ServiceError::new(
                ErrorKind::NotFound,
                "That port is no longer being forwarded",
            ));
        }
        self.publish();
        Ok(())
    }

    fn publish(&self) {
        let list = self
            .state
            .lock()
            .running
            .values()
            .map(|running| running.info.clone())
            .collect();
        self.changed.send_replace(list);
    }

    fn update(&self, id: &str, change: impl FnOnce(&mut PortForward)) {
        if let Some(running) = self.state.lock().running.get_mut(id) {
            change(&mut running.info);
        }
        self.publish();
    }

    async fn listen(
        self,
        id: String,
        cluster: Arc<Cluster>,
        spec: PortForwardSpec,
        destination: Destination,
        listener: TcpListener,
    ) {
        let destination = Arc::new(Mutex::new(destination));
        while let Ok((local, _)) = listener.accept().await {
            let (forwards, id, cluster, spec, destination) = (
                self.clone(),
                id.clone(),
                cluster.clone(),
                spec.clone(),
                destination.clone(),
            );
            tokio::spawn(async move {
                forwards.update(&id, |info| info.connections += 1);
                let result = forwards
                    .connect(&id, &cluster, &spec, &destination, local)
                    .await;
                forwards.update(&id, |info| {
                    info.connections = info.connections.saturating_sub(1);
                    info.error = result.err();
                });
            });
        }
    }

    /// Passes one connection through, finding another pod first if the one in use has gone.
    async fn connect(
        &self,
        id: &str,
        cluster: &Cluster,
        spec: &PortForwardSpec,
        destination: &Mutex<Destination>,
        mut local: TcpStream,
    ) -> Result<(), String> {
        let (namespace, pod, port) = {
            let destination = destination.lock();
            (
                destination.namespace.clone(),
                destination.pod.clone(),
                destination.port,
            )
        };
        let client = cluster.client().await.map_err(|error| error.message)?;
        let api: Api<Pod> = Api::namespaced(client, &namespace);
        let forwarder = match api.portforward(&pod, &[port]).await {
            Ok(forwarder) => forwarder,
            Err(first) => {
                let again = resolve(cluster, spec)
                    .await
                    .map_err(|_| first.to_string())?;
                let (pod, port) = (again.pod.clone(), again.port);
                if pod == destination.lock().pod {
                    return Err(first.to_string());
                }
                *destination.lock() = again;
                self.update(id, |info| {
                    info.pod = pod.clone();
                    info.pod_port = port;
                });
                api.portforward(&pod, &[port])
                    .await
                    .map_err(|error| error.to_string())?
            }
        };
        let mut forwarder = forwarder;
        let mut remote = forwarder
            .take_stream(port)
            .ok_or("The cluster opened no stream to the pod")?;
        let copied = tokio::io::copy_bidirectional(&mut local, &mut remote).await;
        drop(remote);
        forwarder.join().await.ok();
        copied.map(|_| ()).map_err(|error| error.to_string())
    }
}

/// Finds the pod and port that `spec` means.
async fn resolve(cluster: &Cluster, spec: &PortForwardSpec) -> Result<Destination, ServiceError> {
    let target = &spec.target;
    let namespace = target.namespace.to_string();
    let client = cluster.client().await?;
    let pods: Api<Pod> = Api::namespaced(client.clone(), &namespace);
    let invalid = |message: String| ServiceError::new(ErrorKind::Invalid, message);
    if target.kind.is("", "pods") {
        return Ok(Destination {
            namespace,
            pod: target.name.to_string(),
            port: spec.port,
        });
    }
    let (selector, service_port) = if target.kind.is("", "services") {
        let services: Api<Service> = Api::namespaced(client, &namespace);
        let service = services
            .get(&target.name)
            .await
            .map_err(|cause| error(&cause))?;
        let service_spec = service.spec.unwrap_or_default();
        let found = service_spec
            .ports
            .unwrap_or_default()
            .into_iter()
            .find(|port| port.port == i32::from(spec.port))
            .ok_or_else(|| invalid(format!("{} has no port {}", target.name, spec.port)))?;
        let selector = service_spec.selector.unwrap_or_default();
        if selector.is_empty() {
            return Err(invalid(format!(
                "{} selects no pods, so there is nothing to forward to",
                target.name
            )));
        }
        (selector, found.target_port)
    } else {
        let kind = cluster.kind(&target.kind).await?;
        let api = cluster.api(&kind, &namespace).await?;
        let object = api.get(&target.name).await.map_err(|cause| error(&cause))?;
        let labels = object.data["spec"]["selector"]["matchLabels"]
            .as_object()
            .map(|labels| {
                labels
                    .iter()
                    .filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_string())))
                    .collect::<BTreeMap<_, _>>()
            })
            .unwrap_or_default();
        if labels.is_empty() {
            return Err(invalid(
                "Ports can be forwarded to pods, Services and workloads that select pods".into(),
            ));
        }
        (labels, None)
    };
    let selector = selector
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join(",");
    let listed = pods
        .list(&ListParams::default().labels(&selector))
        .await
        .map_err(|cause| error(&cause))?;
    let pod = pick(listed.items)
        .ok_or_else(|| invalid(format!("No pod of {} is running", target.name)))?;
    let port = match service_port {
        None | Some(IntOrString::Int(0)) => spec.port,
        Some(IntOrString::Int(port)) => u16::try_from(port).unwrap_or(spec.port),
        Some(IntOrString::String(name)) => named_port(&pod, &name)
            .ok_or_else(|| invalid(format!("{} has no port called {name}", pod.name_any())))?,
    };
    Ok(Destination {
        namespace,
        pod: pod.name_any(),
        port,
    })
}

/// A running pod, a ready one if there is one.
fn pick(pods: Vec<Pod>) -> Option<Pod> {
    let running = |pod: &Pod| {
        pod.status
            .as_ref()
            .and_then(|status| status.phase.as_deref())
            == Some("Running")
    };
    let ready = |pod: &Pod| {
        let conditions = pod
            .status
            .as_ref()
            .and_then(|status| status.conditions.as_ref());
        conditions
            .into_iter()
            .flatten()
            .any(|condition| condition.type_ == "Ready" && condition.status == "True")
    };
    let mut running: Vec<Pod> = pods.into_iter().filter(running).collect();
    running.sort_by_key(|pod| !ready(pod));
    running.into_iter().next()
}

fn named_port(pod: &Pod, name: &str) -> Option<u16> {
    let spec = pod.spec.as_ref()?;
    spec.containers
        .iter()
        .flat_map(|container| container.ports.iter().flatten())
        .find(|port| port.name.as_deref() == Some(name))
        .and_then(|port| u16::try_from(port.container_port).ok())
}
