//! Shells on nodes, opened from a pod that shares the node's namespaces, as Lens, k9s and
//! `kubectl debug node/…` do.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use k8s_openapi::{
    api::core::v1::{Container, Node, Pod, PodSpec, SecurityContext, Toleration},
    apimachinery::pkg::apis::meta::v1::ObjectMeta,
};
use kube::{
    Api,
    api::{DeleteParams, PostParams},
    runtime::wait::await_condition,
};
use services_api::{ErrorKind, Event, ServiceError};
use tokio::{runtime::Handle, sync::mpsc, time::timeout};

use crate::{
    cluster::{Cluster, error},
    streams::{self, Exec, SHELL, ShellInput},
};

/// Usually exempt from pod security admission, which refuses privileged pods elsewhere.
const NAMESPACE: &str = "kube-system";
/// Has `nsenter`, and is small.
pub const IMAGE: &str = "docker.io/library/busybox:1.37";
const CONTAINER: &str = "shell";
/// Enough for the image to be pulled on a slow node.
const STARTING: Duration = Duration::from_secs(120);
/// In case kubeslop can't remove the pod, such as when it is killed: a working day.
const LIFETIME_SECONDS: &str = "28800";
/// Says which node a pod is a shell for, since a node's name can be too long for a label.
const NODE_ANNOTATION: &str = "kubeslop.dev/node";

/// Container states that won't get better by waiting.
const STUCK: &[&str] = &[
    "ErrImagePull",
    "ImagePullBackOff",
    "InvalidImageName",
    "CreateContainerError",
    "CreateContainerConfigError",
];

pub async fn node_shell(
    cluster: Arc<Cluster>,
    node: String,
    image: Option<String>,
    mut input: mpsc::Receiver<ShellInput>,
    events: mpsc::Sender<Event>,
) {
    let ended = run(&cluster, &node, image, &mut input, &events).await;
    streams::report_end(ended, &events).await;
}

async fn run(
    cluster: &Cluster,
    node: &str,
    image: Option<String>,
    input: &mut mpsc::Receiver<ShellInput>,
    events: &mpsc::Sender<Event>,
) -> Result<Option<String>, ServiceError> {
    let client = cluster.client().await?;
    let nodes: Api<Node> = Api::all(client.clone());
    let found = nodes.get(node).await.map_err(|cause| error(&cause))?;
    let os = found.metadata.labels.as_ref().and_then(|labels| {
        labels
            .get("kubernetes.io/os")
            .or_else(|| labels.get("beta.kubernetes.io/os"))
    });
    if os.is_some_and(|os| os == "windows") {
        let message = "Shells can only be opened on Linux nodes";
        return Err(ServiceError::new(ErrorKind::Unsupported, message));
    }

    let image = image.filter(|image| !image.trim().is_empty());
    let image = image.as_deref().unwrap_or(IMAGE);
    let starting = format!("\x1b[2mStarting a pod on {node} with {image}…\x1b[0m\r\n");
    events
        .send(Event::ShellOutput(starting.into_bytes()))
        .await
        .ok();
    let pods: Api<Pod> = Api::namespaced(client, NAMESPACE);
    let created = pods
        .create(&PostParams::default(), &helper(node, image))
        .await
        .map_err(|cause| error(&cause))?;
    let name = created.metadata.name.unwrap_or_default();
    let _remove = RemoveOnDrop {
        pods: pods.clone(),
        name: name.clone(),
        runtime: Handle::current(),
    };
    match timeout(STARTING, started(&pods, &name)).await {
        Ok(started) => started?,
        Err(_) => {
            let message = format!("The pod on {node} didn't start within two minutes");
            return Err(ServiceError::new(ErrorKind::Other, message));
        }
    }

    // The pod's first process shares the node's, so entering its namespaces is entering the
    // node's.
    let mut command: Vec<String> = ["nsenter", "-t", "1", "-m", "-u", "-i", "-n", "-p", "--"]
        .map(String::from)
        .to_vec();
    command.extend(["sh", "-c", SHELL].map(String::from));
    let exec = Exec {
        namespace: NAMESPACE.into(),
        pod: name,
        container: Some(CONTAINER.into()),
        command,
        no_shell: "This node has no shell, or the image has no nsenter.",
    };
    streams::run_shell(cluster, exec, input, events).await
}

/// A privileged pod in the node's process, network and IPC namespaces, which waits there. It
/// gets no service account token, since it never talks to the API server.
fn helper(node: &str, image: &str) -> Pod {
    let labels = BTreeMap::from([
        ("app.kubernetes.io/name".into(), "node-shell".into()),
        ("app.kubernetes.io/managed-by".into(), "kubeslop".into()),
    ]);
    let annotations = BTreeMap::from([(NODE_ANNOTATION.into(), node.into())]);
    Pod {
        metadata: ObjectMeta {
            generate_name: Some("node-shell-".into()),
            namespace: Some(NAMESPACE.into()),
            labels: Some(labels),
            annotations: Some(annotations),
            ..ObjectMeta::default()
        },
        spec: Some(PodSpec {
            // Placed directly, so it lands on a cordoned node too.
            node_name: Some(node.into()),
            host_pid: Some(true),
            host_network: Some(true),
            host_ipc: Some(true),
            restart_policy: Some("Never".into()),
            termination_grace_period_seconds: Some(0),
            automount_service_account_token: Some(false),
            tolerations: Some(vec![Toleration {
                operator: Some("Exists".into()),
                ..Toleration::default()
            }]),
            containers: vec![Container {
                name: CONTAINER.into(),
                image: Some(image.into()),
                command: Some(vec!["sleep".into(), LIFETIME_SECONDS.into()]),
                security_context: Some(SecurityContext {
                    privileged: Some(true),
                    ..SecurityContext::default()
                }),
                ..Container::default()
            }],
            ..PodSpec::default()
        }),
        status: None,
    }
}

async fn started(pods: &Api<Pod>, name: &str) -> Result<(), ServiceError> {
    let settled = |pod: Option<&Pod>| pod.is_none_or(|pod| running(pod) || trouble(pod).is_some());
    let pod = await_condition(pods.clone(), name, settled)
        .await
        .map_err(|cause| ServiceError::new(ErrorKind::Disconnected, cause.to_string()))?;
    match pod {
        None => Err(ServiceError::new(
            ErrorKind::NotFound,
            "The pod for the shell was removed",
        )),
        Some(pod) => match trouble(&pod) {
            None => Ok(()),
            Some(trouble) => Err(ServiceError::new(ErrorKind::Other, trouble)),
        },
    }
}

fn running(pod: &Pod) -> bool {
    let phase = pod
        .status
        .as_ref()
        .and_then(|status| status.phase.as_deref());
    phase == Some("Running")
}

/// Why the pod won't start, if it won't.
fn trouble(pod: &Pod) -> Option<String> {
    let status = pod.status.as_ref()?;
    if let Some(phase @ ("Failed" | "Succeeded")) = status.phase.as_deref() {
        let reason = status.message.clone().or_else(|| status.reason.clone());
        return Some(reason.unwrap_or_else(|| format!("The pod stopped: {phase}")));
    }
    let containers = status.container_statuses.iter().flatten();
    let waiting = containers.filter_map(|container| container.state.as_ref()?.waiting.as_ref());
    waiting
        .filter(|waiting| {
            waiting
                .reason
                .as_deref()
                .is_some_and(|reason| STUCK.contains(&reason))
        })
        .map(|waiting| {
            let reason = waiting.reason.clone().unwrap_or_default();
            match &waiting.message {
                Some(message) => format!("{reason}: {message}"),
                None => reason,
            }
        })
        .next()
}

/// Removes the pod however the shell ends, including when its stream is dropped mid-way.
struct RemoveOnDrop {
    pods: Api<Pod>,
    name: String,
    runtime: Handle,
}

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let (pods, name) = (self.pods.clone(), std::mem::take(&mut self.name));
        self.runtime.spawn(async move {
            let now = DeleteParams {
                grace_period_seconds: Some(0),
                ..DeleteParams::background()
            };
            if let Err(cause) = pods.delete(&name, &now).await {
                log::warn!("could not remove the node shell's pod {name}: {cause}");
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use k8s_openapi::api::core::v1::{
        ContainerState, ContainerStateWaiting, ContainerStatus, PodStatus,
    };

    use super::*;

    #[test]
    fn the_pod_shares_the_nodes_namespaces_and_nothing_else() {
        let pod = helper("worker-1", IMAGE);
        let spec = pod.spec.unwrap();
        assert_eq!(spec.node_name.as_deref(), Some("worker-1"));
        assert_eq!(
            (spec.host_pid, spec.host_network, spec.host_ipc),
            (Some(true), Some(true), Some(true))
        );
        assert_eq!(spec.automount_service_account_token, Some(false));
        let tolerations = spec.tolerations.unwrap();
        assert_eq!(tolerations[0].operator.as_deref(), Some("Exists"));
        assert_eq!(tolerations[0].key, None, "every taint is tolerated");
        let container = &spec.containers[0];
        assert_eq!(container.image.as_deref(), Some(IMAGE));
        let privileged = container.security_context.as_ref().unwrap().privileged;
        assert_eq!(privileged, Some(true));
        let annotations = pod.metadata.annotations.unwrap();
        assert_eq!(annotations[NODE_ANNOTATION], "worker-1");
    }

    #[test]
    fn a_pod_that_cant_pull_its_image_says_so() {
        let waiting = |reason: &str| Pod {
            status: Some(PodStatus {
                phase: Some("Pending".into()),
                container_statuses: Some(vec![ContainerStatus {
                    state: Some(ContainerState {
                        waiting: Some(ContainerStateWaiting {
                            reason: Some(reason.into()),
                            message: Some("not found".into()),
                        }),
                        ..ContainerState::default()
                    }),
                    ..ContainerStatus::default()
                }]),
                ..PodStatus::default()
            }),
            ..Pod::default()
        };
        assert_eq!(
            trouble(&waiting("ImagePullBackOff")).as_deref(),
            Some("ImagePullBackOff: not found")
        );
        assert_eq!(
            trouble(&waiting("ContainerCreating")),
            None,
            "still starting"
        );
        assert!(!running(&waiting("ContainerCreating")));
    }
}
