//! Changes that take more than one call to the API server.

use std::time::Duration;

use futures::future::join_all;
use k8s_openapi::{
    api::{
        batch::v1::{CronJob, Job},
        core::v1::{Node, Pod},
    },
    apimachinery::pkg::apis::meta::v1::{ObjectMeta, OwnerReference},
};
use kube::{
    Api, Client,
    api::{EvictParams, ListParams, Patch, PatchParams},
};
use serde_json::json;
use services_api::{ErrorKind, KindId, ObjectDetail, ObjectRef, ServiceError};
use tokio::time::{Instant, sleep};

use crate::cluster::{Cluster, error};

/// How long a pod that a disruption budget holds back is tried again before draining gives up.
const DRAIN_PATIENCE: Duration = Duration::from_secs(60);
/// kubectl waits as long between tries.
const EVICT_AGAIN_AFTER: Duration = Duration::from_secs(5);
/// Failures named in the message; the rest are counted.
const NAMED_FAILURES: usize = 5;

/// Marks a Job as started by hand rather than by the schedule, as kubectl does.
const INSTANTIATE: &str = "cronjob.kubernetes.io/instantiate";

pub async fn trigger(cluster: &Cluster, cronjob: &ObjectRef) -> Result<ObjectDetail, ServiceError> {
    let client = cluster.client().await?;
    let cronjobs: Api<CronJob> = Api::namespaced(client, &cronjob.namespace);
    let found = cronjobs
        .get(&cronjob.name)
        .await
        .map_err(|cause| error(&cause))?;
    let job = job_from(&found);
    let manifest = serde_json::to_string(&job)
        .map_err(|cause| ServiceError::new(ErrorKind::Other, cause.to_string()))?;
    super::create(
        cluster,
        &KindId::new("batch", "v1", "jobs"),
        &manifest,
        false,
    )
    .await
}

/// What `kubectl create job --from=cronjob/…` makes, except that the API server picks the name,
/// and the owner reference doesn't block the CronJob's deletion, which would need the right to
/// change the CronJob as well.
fn job_from(cronjob: &CronJob) -> Job {
    let template = cronjob.spec.job_template.clone();
    let meta = template.metadata.unwrap_or_default();
    let name = cronjob.metadata.name.clone().unwrap_or_default();
    let mut annotations = meta.annotations.unwrap_or_default();
    annotations.insert(INSTANTIATE.into(), "manual".into());
    let owner = OwnerReference {
        api_version: "batch/v1".into(),
        kind: "CronJob".into(),
        name: name.clone(),
        uid: cronjob.metadata.uid.clone().unwrap_or_default(),
        controller: Some(true),
        block_owner_deletion: None,
    };
    Job {
        metadata: ObjectMeta {
            generate_name: Some(format!("{name}-manual-")),
            namespace: cronjob.metadata.namespace.clone(),
            labels: meta.labels,
            annotations: Some(annotations),
            owner_references: Some(vec![owner]),
            ..ObjectMeta::default()
        },
        spec: template.spec,
        status: None,
    }
}

pub async fn drain(cluster: &Cluster, node: &str) -> Result<(), ServiceError> {
    let client = cluster.client().await?;
    let nodes: Api<Node> = Api::all(client.clone());
    let cordon = Patch::Merge(json!({ "spec": { "unschedulable": true } }));
    nodes
        .patch(node, &PatchParams::default(), &cordon)
        .await
        .map_err(|cause| error(&cause))?;

    let pods: Api<Pod> = Api::all(client.clone());
    let on_node = ListParams::default().fields(&format!("spec.nodeName={node}"));
    let found = pods.list(&on_node).await.map_err(|cause| error(&cause))?;
    let deadline = Instant::now() + DRAIN_PATIENCE;
    let client = cluster.client_without_retries().await?;
    let leaving = found.items.into_iter().filter(must_leave);
    let evictions = leaving.map(|pod| {
        let client = client.clone();
        async move {
            let failed = evict(client, &pod, deadline).await.err();
            failed.map(|failure| (place(&pod), failure))
        }
    });
    let failures: Vec<_> = join_all(evictions).await.into_iter().flatten().collect();
    match failures.first() {
        None => Ok(()),
        Some((_, first)) => {
            let mut message = format!(
                "{node} is cordoned, but {} couldn't be evicted:",
                match failures.len() {
                    1 => "a pod".to_string(),
                    count => format!("{count} pods"),
                }
            );
            for (pod, failure) in failures.iter().take(NAMED_FAILURES) {
                message += &format!("\n{pod}: {}", failure.message);
            }
            if failures.len() > NAMED_FAILURES {
                message += &format!("\nand {} more", failures.len() - NAMED_FAILURES);
            }
            Err(ServiceError::new(first.kind, message))
        }
    }
}

/// Everything but what kubectl's `--ignore-daemonsets` leaves, the node's own static pods, and
/// pods already on their way out.
fn must_leave(pod: &Pod) -> bool {
    let meta = &pod.metadata;
    let mirror = meta
        .annotations
        .as_ref()
        .is_some_and(|annotations| annotations.contains_key("kubernetes.io/config.mirror"));
    let daemon = meta
        .owner_references
        .iter()
        .flatten()
        .any(|owner| owner.kind == "DaemonSet" && owner.controller == Some(true));
    !mirror && !daemon && meta.deletion_timestamp.is_none()
}

fn place(pod: &Pod) -> String {
    let meta = &pod.metadata;
    format!(
        "{}/{}",
        meta.namespace.as_deref().unwrap_or_default(),
        meta.name.as_deref().unwrap_or_default()
    )
}

/// Asks for the pod to go, again while a disruption budget says not yet.
async fn evict(client: Client, pod: &Pod, deadline: Instant) -> Result<(), ServiceError> {
    let meta = &pod.metadata;
    let namespace = meta.namespace.as_deref().unwrap_or_default();
    let name = meta.name.as_deref().unwrap_or_default();
    let pods: Api<Pod> = Api::namespaced(client, namespace);
    loop {
        match pods.evict(name, &EvictParams::default()).await {
            Ok(_) => return Ok(()),
            // Gone already, which is what was wanted.
            Err(kube::Error::Api(status)) if status.code == 404 => return Ok(()),
            Err(kube::Error::Api(status))
                if status.code == 429 && Instant::now() + EVICT_AGAIN_AFTER < deadline =>
            {
                sleep(EVICT_AGAIN_AFTER).await;
            }
            Err(cause) => return Err(error(&cause)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use k8s_openapi::{
        api::batch::v1::{CronJobSpec, JobSpec, JobTemplateSpec},
        apimachinery::pkg::apis::meta::v1::Time,
    };

    use super::*;

    fn owned_by(kind: &str, controller: bool) -> Option<Vec<OwnerReference>> {
        Some(vec![OwnerReference {
            kind: kind.into(),
            controller: Some(controller),
            ..OwnerReference::default()
        }])
    }

    #[test]
    fn daemons_static_pods_and_leaving_pods_stay() {
        let pod = |meta: ObjectMeta| Pod {
            metadata: meta,
            ..Pod::default()
        };
        assert!(must_leave(&pod(ObjectMeta {
            owner_references: owned_by("ReplicaSet", true),
            ..ObjectMeta::default()
        })));
        assert!(must_leave(&pod(ObjectMeta::default())), "no owner at all");
        assert!(must_leave(&pod(ObjectMeta {
            owner_references: owned_by("DaemonSet", false),
            ..ObjectMeta::default()
        })));
        assert!(!must_leave(&pod(ObjectMeta {
            owner_references: owned_by("DaemonSet", true),
            ..ObjectMeta::default()
        })));
        let mirror = BTreeMap::from([("kubernetes.io/config.mirror".into(), "x".into())]);
        assert!(!must_leave(&pod(ObjectMeta {
            annotations: Some(mirror),
            ..ObjectMeta::default()
        })));
        assert!(!must_leave(&pod(ObjectMeta {
            deletion_timestamp: Some(Time(jiff::Timestamp::now())),
            ..ObjectMeta::default()
        })));
    }

    #[test]
    fn a_job_is_made_from_the_template_and_owned_by_the_cronjob() {
        let template = JobTemplateSpec {
            metadata: Some(ObjectMeta {
                labels: Some(BTreeMap::from([("app".into(), "nightly".into())])),
                ..ObjectMeta::default()
            }),
            spec: Some(JobSpec {
                backoff_limit: Some(2),
                ..JobSpec::default()
            }),
        };
        let cronjob = CronJob {
            metadata: ObjectMeta {
                name: Some("nightly".into()),
                namespace: Some("shop".into()),
                uid: Some("1234".into()),
                ..ObjectMeta::default()
            },
            spec: CronJobSpec {
                schedule: "0 3 * * *".into(),
                job_template: template,
                ..CronJobSpec::default()
            },
            status: None,
        };
        let job = job_from(&cronjob);
        let meta = &job.metadata;
        assert_eq!(meta.generate_name.as_deref(), Some("nightly-manual-"));
        assert_eq!(meta.namespace.as_deref(), Some("shop"));
        assert_eq!(meta.labels.as_ref().unwrap()["app"], "nightly");
        assert_eq!(meta.annotations.as_ref().unwrap()[INSTANTIATE], "manual");
        let owner = &meta.owner_references.as_ref().unwrap()[0];
        assert_eq!((&*owner.kind, &*owner.uid), ("CronJob", "1234"));
        assert_eq!(owner.controller, Some(true));
        assert_eq!(job.spec.unwrap().backoff_limit, Some(2));

        let manifest = serde_json::to_value(job_from(&cronjob)).unwrap();
        assert_eq!(manifest["kind"], "Job");
        assert_eq!(manifest["apiVersion"], "batch/v1");
    }
}
