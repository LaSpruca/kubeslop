//! Usage history from Google Cloud Monitoring, for GKE clusters. GKE records every container's
//! CPU and memory there, and Cloud Monitoring answers PromQL like a Prometheus does, so the same
//! queries serve once the names are its own.
//!
//! Add [`CloudMonitoring`] to a backend with `KubeServices::with_metrics_source`.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use futures::{FutureExt as _, future::BoxFuture};
use kube::{Client, Config};
use serde::Deserialize;
use serde_json::Value;
use services::{Cluster, MetricsSource, UsageSource, connect, prometheus::allotted};
use services_api::{ErrorKind, ServiceError};

const MONITORING: &str = "https://monitoring.googleapis.com";
const METADATA: &str = "http://metadata.google.internal";
/// After it fails, Cloud Monitoring isn't asked again for a while: it would fail the same way.
const AFTER_FAILING: Duration = Duration::from_secs(600);

/// Where a GKE cluster is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Gke {
    pub project: String,
    pub location: String,
    pub cluster: String,
}

impl Gke {
    /// The names `gcloud container clusters get-credentials` gives contexts:
    /// `gke_PROJECT_LOCATION_CLUSTER`. None of the three can hold an underscore.
    pub fn from_name(name: &str) -> Option<Self> {
        let mut parts = name.split('_');
        let (Some("gke"), Some(project), Some(location), Some(cluster), None) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ) else {
            return None;
        };
        let fine = |part: &str| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b':'))
        };
        (fine(project) && fine(location) && fine(cluster)).then(|| Self {
            project: project.into(),
            location: location.into(),
            cluster: cluster.into(),
        })
    }

    /// Selects this cluster's containers in a namespace whose pods match `pods`.
    pub fn selector(&self, namespace: &str, pods: &str) -> String {
        format!(
            r#"monitored_resource="k8s_container",project_id="{}",location="{}",cluster_name="{}",namespace_name="{namespace}",pod_name=~"{pods}""#,
            self.project, self.location, self.cluster
        )
    }
}

/// Looks for usage in Cloud Monitoring when a cluster is in GKE.
#[derive(Clone, Copy, Debug, Default)]
pub struct CloudMonitoring;

impl MetricsSource for CloudMonitoring {
    fn find<'a>(&'a self, cluster: &'a Cluster) -> BoxFuture<'a, Option<Arc<dyn UsageSource>>> {
        async move {
            find(cluster)
                .await
                .map(|gke| Arc::new(gke) as Arc<dyn UsageSource>)
        }
        .boxed()
    }
}

impl UsageSource for Gke {
    fn name(&self) -> String {
        "Google Cloud Monitoring".into()
    }

    /// GKE measures every minute.
    fn finest_step(&self) -> i64 {
        60
    }

    fn queries(&self, namespace: &str, pods: &str, step: i64) -> (String, String) {
        let window = step.max(180);
        let containers = self.selector(namespace, pods);
        (
            format!(
                "sum(rate(kubernetes_io:container_cpu_core_usage_time{{{containers}}}[{window}s]))"
            ),
            // What can't be reclaimed, as the working set is.
            format!(
                r#"sum(kubernetes_io:container_memory_used_bytes{{{containers},memory_type="non-evictable"}})"#
            ),
        )
    }

    /// GKE measures running containers only.
    fn allotted_queries(&self, namespace: &str, pods: &str) -> [String; 4] {
        let containers = self.selector(namespace, pods);
        let all = format!("kubernetes_io:container_uptime{{{containers}}}");
        [
            ("request", "cpu"),
            ("limit", "cpu"),
            ("request", "memory"),
            ("limit", "memory"),
        ]
        .map(|(which, resource)| {
            let unit = if resource == "cpu" { "cores" } else { "bytes" };
            let set = format!("kubernetes_io:container_{resource}_{which}_{unit}{{{containers}}}");
            allotted(&set, &all)
        })
    }

    fn range<'a>(
        &'a self,
        cluster: &'a Cluster,
        query_string: &'a str,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        query_range(cluster, self, query_string).boxed()
    }

    fn failed<'a>(&'a self, cluster: &'a Cluster, why: &'a str) -> BoxFuture<'a, ()> {
        failed(cluster, why).boxed()
    }
}

#[derive(Default)]
pub struct Known {
    looked: bool,
    gke: Option<Gke>,
    client: Option<(Client, Option<Instant>)>,
    failed_at: Option<Instant>,
}

pub type State = tokio::sync::Mutex<Known>;

/// Where the cluster is in GKE, if it is a GKE cluster and Cloud Monitoring hasn't just failed.
pub async fn find(cluster: &Cluster) -> Option<Gke> {
    let state = cluster.kept::<State>();
    let mut known = state.lock().await;
    if known
        .failed_at
        .is_some_and(|failed| failed.elapsed() < AFTER_FAILING)
    {
        return None;
    }
    if !known.looked {
        known.looked = true;
        known.gke = match cluster.in_cluster() {
            true => from_metadata().await,
            false => cluster
                .kubeconfig_names()
                .iter()
                .find_map(|name| Gke::from_name(name)),
        };
    }
    known.gke.clone()
}

/// Notes that Cloud Monitoring couldn't help, so it is left alone for a while.
pub async fn failed(cluster: &Cluster, why: &str) {
    log::info!(
        "Cloud Monitoring can't be used for {}: {why}",
        cluster.context
    );
    let state = cluster.kept::<State>();
    let mut known = state.lock().await;
    known.failed_at = Some(Instant::now());
    known.client = None;
}

/// Runs a PromQL range query against Cloud Monitoring, as the person or pod signs in.
pub async fn query_range(
    cluster: &Cluster,
    gke: &Gke,
    query_string: &str,
) -> Result<Value, ServiceError> {
    let client = client(cluster).await?;
    let path = format!(
        "/v1/projects/{}/location/global/prometheus/api/v1/query_range?{query_string}",
        gke.project
    );
    let request = http::Request::get(path)
        .header(http::header::ACCEPT, "application/json")
        .body(Vec::new())
        .map_err(|error| ServiceError::new(ErrorKind::Other, error.to_string()))?;
    client.request(request).await.map_err(|cause| {
        let mut error = services::error(&cause);
        if error.kind == ErrorKind::Forbidden {
            error.message = "Cloud Monitoring refused: it may be turned off for the project, \
                             or reading it isn't allowed"
                .into();
        }
        error
    })
}

/// A client for Cloud Monitoring, made once and again when its token runs out.
async fn client(cluster: &Cluster) -> Result<Client, ServiceError> {
    let state = cluster.kept::<State>();
    let mut known = state.lock().await;
    if let Some((client, expires)) = &known.client
        && expires.is_none_or(|expires| Instant::now() < expires)
    {
        return Ok(client.clone());
    }
    let made = match cluster.in_cluster() {
        // The sign-in plugin keeps its own token fresh.
        false => cluster
            .google_client(MONITORING)
            .await?
            .map(|client| (client, None))
            .ok_or_else(|| {
                ServiceError::new(
                    ErrorKind::Forbidden,
                    "This context doesn't sign in with gke-gcloud-auth-plugin",
                )
            })?,
        true => {
            let (token, lasts) = metadata_token().await?;
            let mut config = Config::new(
                MONITORING
                    .parse()
                    .map_err(|_| ServiceError::new(ErrorKind::Other, "bad URL"))?,
            );
            config.auth_info.token = Some(token.into());
            let client = connect(config).await?;
            // A minute early, so it isn't used as it runs out.
            let expires = Instant::now() + lasts.saturating_sub(Duration::from_secs(60));
            (client, Some(expires))
        }
    };
    known.client = Some(made.clone());
    Ok(made.0)
}

/// The metadata server every GKE node and pod can reach, which knows the project and cluster.
async fn metadata_client() -> Result<Client, ServiceError> {
    let mut config = Config::new(
        METADATA
            .parse()
            .map_err(|_| ServiceError::new(ErrorKind::Other, "bad URL"))?,
    );
    // Outside Google Cloud the name doesn't resolve, which shouldn't hold anything up.
    config.connect_timeout = Some(Duration::from_secs(2));
    config.read_timeout = Some(Duration::from_secs(5));
    config.default_retry = false;
    connect(config).await
}

async fn metadata(client: &Client, path: &str) -> Option<String> {
    let request = http::Request::get(format!("/computeMetadata/v1/{path}"))
        .header("Metadata-Flavor", "Google")
        .body(Vec::new())
        .ok()?;
    let text = client.request_text(request).await.ok()?;
    Some(text.trim().to_string()).filter(|text| !text.is_empty())
}

async fn from_metadata() -> Option<Gke> {
    let client = metadata_client().await.ok()?;
    Some(Gke {
        project: metadata(&client, "project/project-id").await?,
        location: metadata(&client, "instance/attributes/cluster-location").await?,
        cluster: metadata(&client, "instance/attributes/cluster-name").await?,
    })
}

/// A token for the pod's Google service account, through Workload Identity, and how long it
/// lasts.
async fn metadata_token() -> Result<(String, Duration), ServiceError> {
    #[derive(Deserialize)]
    struct Token {
        access_token: String,
        expires_in: u64,
    }
    let unavailable =
        || ServiceError::new(ErrorKind::Forbidden, "No Google token is available here");
    let client = metadata_client().await.map_err(|_| unavailable())?;
    let text = metadata(&client, "instance/service-accounts/default/token")
        .await
        .ok_or_else(unavailable)?;
    let token: Token = serde_json::from_str(&text).map_err(|_| unavailable())?;
    Ok((token.access_token, Duration::from_secs(token.expires_in)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gke_contexts_are_told_by_their_names() {
        assert_eq!(
            Gke::from_name("gke_acme-staging_us-west2_main"),
            Some(Gke {
                project: "acme-staging".into(),
                location: "us-west2".into(),
                cluster: "main".into(),
            })
        );
        // Domain-scoped projects have a colon.
        assert!(Gke::from_name("gke_example.com:acme_europe-west4-a_web").is_some());
        for name in [
            "gke-prod",
            "gke_acme_us-west2",
            "gke_acme_us-west2_main_extra",
            "kind-local",
            "gke__us-west2_main",
            "gke_acme_us-west2_ma\"in",
        ] {
            assert_eq!(Gke::from_name(name), None, "{name}");
        }
    }

    #[test]
    fn limits_are_asked_of_running_containers() {
        let gke = Gke {
            project: "acme".into(),
            location: "us-east1".into(),
            cluster: "prod".into(),
        };
        let [cpu_request, cpu_limit, memory_request, memory_limit] =
            gke.allotted_queries("shop", "web-.*");
        let containers = r#"monitored_resource="k8s_container",project_id="acme",location="us-east1",cluster_name="prod",namespace_name="shop",pod_name=~"web-.*""#;
        assert!(cpu_request.contains(&format!(
            "kubernetes_io:container_cpu_request_cores{{{containers}}}"
        )));
        assert!(cpu_limit.contains(&format!(
            "kubernetes_io:container_cpu_limit_cores{{{containers}}}"
        )));
        assert!(memory_request.contains(&format!(
            "kubernetes_io:container_memory_request_bytes{{{containers}}}"
        )));
        assert!(memory_limit.contains(&format!(
            "count(kubernetes_io:container_uptime{{{containers}}})"
        )));
    }

    #[test]
    fn containers_are_selected_within_their_cluster() {
        let gke = Gke::from_name("gke_acme_us-west2_main").unwrap();
        assert_eq!(
            gke.selector("shop", "web-.*"),
            r#"monitored_resource="k8s_container",project_id="acme",location="us-west2",cluster_name="main",namespace_name="shop",pod_name=~"web-.*""#
        );
    }
}
