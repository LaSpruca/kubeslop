//! Usage history from Google Cloud Monitoring, for GKE clusters. GKE records every container's
//! CPU and memory there, and Cloud Monitoring answers PromQL like a Prometheus does, so the same
//! queries serve once the names are its own.
//!
//! An extension: installed from the store, it reaches only Cloud Monitoring and the metadata
//! server, and asks kubeslop to sign its requests to Google as whoever is signed in for the
//! cluster. It never sees their token.

use kubeslop_extension::{
    ActionResult, Contribution, Error, ErrorKind, Extension, ExtensionInfo, GOOGLE, Host,
    HttpRequest, MetricsAnswer, MetricsContribution, MetricsRequest, Target, UiNode,
    UsageSource, Value, allotted, json, serde_json, unknown,
};
use serde::{Deserialize, Serialize};

pub const ID: &str = "nz.laspruca.kubeslop.gcp";
const MONITORING: &str = "https://monitoring.googleapis.com";
const METADATA: &str = "http://metadata.google.internal/computeMetadata/v1";
const NAME: &str = "Google Cloud Monitoring";

/// Where a GKE cluster is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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

    pub fn queries(&self, namespace: &str, pods: &str, step: i64) -> (String, String) {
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
    pub fn allotted_queries(&self, namespace: &str, pods: &str) -> [String; 4] {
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
}

/// A part of a GKE name: one that can't break out of a PromQL string or a URL path.
fn fine(part: &str) -> bool {
    !part.is_empty()
        && part
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b':'))
}

/// Finds usage history in Cloud Monitoring when a cluster is in GKE.
#[derive(Clone, Copy, Debug, Default)]
pub struct CloudMonitoring;

impl Extension for CloudMonitoring {
    fn info(&self) -> ExtensionInfo {
        ExtensionInfo {
            id: ID.into(),
            name: "Google Cloud Monitoring".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            contributions: vec![Contribution::Metrics(MetricsContribution {
                name: NAME.into(),
            })],
        }
    }

    fn render(&self, _: &dyn Host, _: &Target, view: &str, _: &Value) -> Result<UiNode, Error> {
        Err(unknown("view", view))
    }

    fn invoke(
        &self,
        _: &dyn Host,
        _: &Target,
        action: &str,
        _: &Value,
    ) -> Result<ActionResult, Error> {
        Err(unknown("action", action))
    }

    fn metrics(
        &self,
        host: &dyn Host,
        _: &Target,
        request: &MetricsRequest,
    ) -> Result<MetricsAnswer, Error> {
        match request {
            MetricsRequest::Find => Ok(MetricsAnswer::Found(find(host).map(|gke| UsageSource {
                name: NAME.into(),
                // GKE measures every minute.
                finest_step: 60,
                source: json!(gke),
            }))),
            MetricsRequest::Queries {
                source,
                namespace,
                pods,
                step,
            } => {
                let (cpu, memory) = gke(source)?.queries(namespace, pods, *step);
                Ok(MetricsAnswer::Queries { cpu, memory })
            }
            MetricsRequest::Allotted {
                source,
                namespace,
                pods,
            } => Ok(MetricsAnswer::Allotted(
                gke(source)?.allotted_queries(namespace, pods),
            )),
            MetricsRequest::Range { source, query } => {
                query_range(host, &gke(source)?, query).map(MetricsAnswer::Range)
            }
        }
    }
}

/// What `find` answered, handed back. Checked again, as it goes into URLs and queries.
fn gke(source: &Value) -> Result<Gke, Error> {
    let gke: Gke = serde_json::from_value(source.clone())
        .map_err(|error| Error::new(ErrorKind::Invalid, error.to_string()))?;
    match fine(&gke.project) && fine(&gke.location) && fine(&gke.cluster) {
        true => Ok(gke),
        false => Err(Error::new(ErrorKind::Invalid, "That isn't a GKE cluster")),
    }
}

/// Where the cluster is in GKE: from the metadata server in a cluster, or else from the names
/// kubeconfig gives it.
pub fn find(host: &dyn Host) -> Option<Gke> {
    let cluster = host.cluster();
    match cluster.in_cluster {
        true => from_metadata(host),
        false => cluster
            .kubeconfig_names
            .iter()
            .find_map(|name| Gke::from_name(name)),
    }
}

fn from_metadata(host: &dyn Host) -> Option<Gke> {
    let ask = |path: &str| {
        let request =
            HttpRequest::get(format!("{METADATA}/{path}")).header("Metadata-Flavor", "Google");
        let response = host.fetch(request).ok().filter(|response| response.ok())?;
        Some(response.body.trim().to_string()).filter(|text| !text.is_empty())
    };
    let gke = Gke {
        project: ask("project/project-id")?,
        location: ask("instance/attributes/cluster-location")?,
        cluster: ask("instance/attributes/cluster-name")?,
    };
    (fine(&gke.project) && fine(&gke.location) && fine(&gke.cluster)).then_some(gke)
}

/// Runs a PromQL range query against Cloud Monitoring, signed in as whoever is signed in for
/// the cluster.
pub fn query_range(host: &dyn Host, gke: &Gke, query_string: &str) -> Result<Value, Error> {
    let url = format!(
        "{MONITORING}/v1/projects/{}/location/global/prometheus/api/v1/query_range?{query_string}",
        gke.project
    );
    let request = HttpRequest::get(url)
        .header("Accept", "application/json")
        .signed_with(GOOGLE);
    let response = host.fetch(request)?;
    match response.status {
        200..300 => serde_json::from_str(&response.body).map_err(|error| {
            Error::new(
                ErrorKind::Other,
                format!("Cloud Monitoring answered with something unreadable: {error}"),
            )
        }),
        401 | 403 => Err(Error::new(
            ErrorKind::Forbidden,
            "Cloud Monitoring refused: it may be turned off for the project, or reading it \
             isn't allowed",
        )),
        status => Err(Error::new(
            ErrorKind::Other,
            format!("Cloud Monitoring answered {status}"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use kubeslop_extension::{ClusterInfo, HttpResponse, KubeRequest, Level};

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

    /// A host that answers fetches from a list, and remembers what was asked.
    struct Answering {
        cluster: ClusterInfo,
        answers: Vec<(&'static str, u16, &'static str)>,
        asked: RefCell<Vec<HttpRequest>>,
    }

    impl Host for Answering {
        fn kubernetes(&self, _: KubeRequest) -> Result<Value, Error> {
            Err(Error::new(ErrorKind::Forbidden, "no"))
        }

        fn config(&self) -> Value {
            Value::Null
        }

        fn log(&self, _: Level, _: &str) {}

        fn cluster(&self) -> ClusterInfo {
            self.cluster.clone()
        }

        fn fetch(&self, request: HttpRequest) -> Result<HttpResponse, Error> {
            self.asked.borrow_mut().push(request.clone());
            let (_, status, body) = self
                .answers
                .iter()
                .find(|(ending, _, _)| request.url.contains(ending))
                .ok_or_else(|| Error::new(ErrorKind::Disconnected, "nothing there"))?;
            Ok(HttpResponse {
                status: *status,
                headers: Vec::new(),
                body: (*body).into(),
            })
        }
    }

    fn host(in_cluster: bool, answers: Vec<(&'static str, u16, &'static str)>) -> Answering {
        Answering {
            cluster: ClusterInfo {
                context: "gke_acme_us-west2_main".into(),
                kubeconfig_names: match in_cluster {
                    true => Vec::new(),
                    false => vec!["gke_acme_us-west2_main".into()],
                },
                in_cluster,
            },
            answers,
            asked: RefCell::default(),
        }
    }

    fn target() -> Target {
        Target {
            context: "gke_acme_us-west2_main".into(),
            object: None,
        }
    }

    #[test]
    fn clusters_are_found_by_name_or_from_the_metadata_server() {
        let by_name = host(false, Vec::new());
        let answer = CloudMonitoring
            .metrics(&by_name, &target(), &MetricsRequest::Find)
            .unwrap();
        let MetricsAnswer::Found(Some(found)) = answer else {
            panic!("{answer:?}")
        };
        assert_eq!(found.finest_step, 60);
        assert_eq!(found.source["project"], "acme");
        assert!(by_name.asked.borrow().is_empty());

        let in_cluster = host(
            true,
            vec![
                ("project-id", 200, "acme\n"),
                ("cluster-location", 200, "us-west2"),
                ("cluster-name", 200, "main"),
            ],
        );
        assert_eq!(find(&in_cluster), Gke::from_name("gke_acme_us-west2_main"));
        assert!(in_cluster.asked.borrow().iter().all(|request| {
            request.credentials.is_none()
                && request
                    .headers
                    .contains(&("Metadata-Flavor".into(), "Google".into()))
        }));

        // Outside Google Cloud the metadata server can't be reached.
        assert_eq!(find(&host(true, Vec::new())), None);
    }

    #[test]
    fn range_queries_are_signed_with_google_credentials() {
        let monitoring = host(
            false,
            vec![("query_range", 200, r#"{"status":"success","data":{}}"#)],
        );
        let source = json!(Gke::from_name("gke_acme_us-west2_main").unwrap());
        let answer = CloudMonitoring
            .metrics(
                &monitoring,
                &target(),
                &MetricsRequest::Range {
                    source: source.clone(),
                    query: "query=up&start=0&end=60&step=60".into(),
                },
            )
            .unwrap();
        assert_eq!(
            answer,
            MetricsAnswer::Range(json!({"status": "success", "data": {}}))
        );
        let asked = monitoring.asked.borrow();
        assert_eq!(asked[0].credentials.as_deref(), Some(GOOGLE));
        assert_eq!(
            asked[0].url,
            "https://monitoring.googleapis.com/v1/projects/acme/location/global/prometheus/api/v1/query_range?query=up&start=0&end=60&step=60"
        );

        let refused = host(false, vec![("query_range", 403, "")]);
        let error = query_range(&refused, &Gke::from_name("gke_a_b_c").unwrap(), "query=up")
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Forbidden);
    }

    #[test]
    fn sources_handed_back_are_checked_again() {
        let forged = json!({"project": "acme/../other", "location": "a", "cluster": "b"});
        assert!(gke(&forged).is_err());
    }
}
