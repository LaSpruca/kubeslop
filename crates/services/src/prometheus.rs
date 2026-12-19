//! Usage history from a Prometheus in the cluster, or from Google Cloud Monitoring for a GKE
//! cluster, which answers the same queries. Prometheus is reached through the API server's proxy,
//! so it needs nothing beyond what kubeconfig already allows. Either remembers usage from before
//! anybody looked.

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use jiff::Timestamp;
use serde_json::Value;
use services_api::{
    Allotted, ErrorKind, Event, KindId, MetricsSnapshot, ObjectRef, Sample, ServiceError,
};
use tokio::{sync::mpsc, time::sleep};

use crate::{
    cluster::Cluster,
    gcp::{self, Gke},
    streams::{query_value, requests_and_limits},
};

/// How long a search for Prometheus is trusted, found or not.
const LOOK_AGAIN: Duration = Duration::from_secs(300);
/// About this many points across a chart, whatever its range.
const POINTS: i64 = 240;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prometheus {
    namespace: String,
    service: String,
    /// A port's name or number.
    port: String,
}

/// The last search for Prometheus, and when it was made.
pub type Found = tokio::sync::Mutex<Option<(Instant, Option<Prometheus>)>>;

/// Somewhere usage history can be asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    Prometheus(Prometheus),
    CloudMonitoring(Gke),
}

impl Source {
    /// How the charts say where usage came from.
    pub fn name(&self) -> String {
        match self {
            Self::Prometheus(prometheus) => format!(
                "Prometheus at {}/{}",
                prometheus.namespace, prometheus.service
            ),
            Self::CloudMonitoring(_) => "Google Cloud Monitoring".into(),
        }
    }

    /// The fewest seconds between points. Prometheus seldom scrapes more often than every 15
    /// seconds; GKE measures every minute.
    fn finest_step(&self) -> i64 {
        match self {
            Self::Prometheus(_) => 15,
            Self::CloudMonitoring(_) => 60,
        }
    }

    /// CPU and memory used by the containers of the pods in `namespace` that match `pods`.
    /// A rate needs a few measurements inside its window to mean anything.
    fn queries(&self, namespace: &str, pods: &str, step: i64) -> (String, String) {
        match self {
            Self::Prometheus(_) => {
                let window = step.max(120);
                let containers = format!(
                    r#"namespace="{namespace}",pod=~"{pods}",container!="",container!="POD""#
                );
                (
                    format!(
                        "sum(rate(container_cpu_usage_seconds_total{{{containers}}}[{window}s]))"
                    ),
                    format!("sum(container_memory_working_set_bytes{{{containers}}})"),
                )
            }
            Self::CloudMonitoring(gke) => {
                let window = step.max(180);
                let containers = gke.selector(namespace, pods);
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
        }
    }

    /// The CPU requests and limits, then the memory ones, of the containers of running pods, as
    /// [`allotted`] writes them. Prometheus learns them from kube-state-metrics, if it is there.
    fn allotted_queries(&self, namespace: &str, pods: &str) -> [String; 4] {
        let (containers, of): (String, Box<dyn Fn(&str, &str) -> String>) = match self {
            Self::Prometheus(_) => {
                let pods = format!(r#"namespace="{namespace}",pod=~"{pods}""#);
                // Each once: two copies of kube-state-metrics are scraped twice.
                let running = format!(
                    r#"(max by (namespace, pod) (kube_pod_status_phase{{{pods},phase="Running"}}) == 1)"#
                );
                let of_running = move |series: String| {
                    format!(
                        "max by (namespace, pod, container) ({series}) \
                         * on (namespace, pod) group_left () {running}"
                    )
                };
                (
                    of_running(format!("kube_pod_container_info{{{pods}}}")),
                    Box::new(move |which, resource| {
                        of_running(format!(
                            r#"kube_pod_container_resource_{which}s{{{pods},resource="{resource}"}}"#
                        ))
                    }),
                )
            }
            // GKE measures running containers only.
            Self::CloudMonitoring(gke) => {
                let containers = gke.selector(namespace, pods);
                (
                    format!("kubernetes_io:container_uptime{{{containers}}}"),
                    Box::new(move |which, resource| {
                        let unit = if resource == "cpu" { "cores" } else { "bytes" };
                        format!("kubernetes_io:container_{resource}_{which}_{unit}{{{containers}}}")
                    }),
                )
            }
        };
        [
            ("request", "cpu"),
            ("limit", "cpu"),
            ("request", "memory"),
            ("limit", "memory"),
        ]
        .map(|(which, resource)| allotted(&of(which, resource), &containers))
    }

    async fn range(
        &self,
        cluster: &Cluster,
        query: &str,
        start: i64,
        end: i64,
        step: i64,
    ) -> Result<Value, ServiceError> {
        let query_string = format!(
            "query={}&start={start}&end={end}&step={step}",
            query_value(query)
        );
        match self {
            Self::Prometheus(prometheus) => {
                let path = prometheus.path(&format!("query_range?{query_string}"));
                cluster.get(&path).await
            }
            Self::CloudMonitoring(gke) => gcp::query_range(cluster, gke, &query_string).await,
        }
    }
}

impl Prometheus {
    fn path(&self, api: &str) -> String {
        format!(
            "/api/v1/namespaces/{}/services/{}:{}/proxy/api/v1/{api}",
            self.namespace, self.service, self.port
        )
    }

    /// What somebody wrote instead of letting it be looked for: `namespace/service[:port]`.
    fn parse(text: &str) -> Option<Self> {
        let (namespace, service) = text.trim().split_once('/')?;
        let (service, port) = service.split_once(':').unwrap_or((service, "9090"));
        let fine = |part: &str| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.'))
        };
        (fine(namespace) && fine(service) && fine(port)).then(|| Self {
            namespace: namespace.into(),
            service: service.into(),
            port: port.into(),
        })
    }
}

/// Where to ask for usage history, in order: the Prometheus named, alone; or else Cloud
/// Monitoring for a GKE cluster, then a Prometheus found in the cluster. Nothing when the name is
/// `off`.
pub async fn sources(cluster: &Cluster, named: Option<&str>) -> Vec<Source> {
    if let Some(named) = named.map(str::trim).filter(|named| !named.is_empty()) {
        if named.eq_ignore_ascii_case("off") {
            return Vec::new();
        }
        let parsed = Prometheus::parse(named);
        if parsed.is_none() {
            log::warn!("{named:?} isn't a Prometheus service; write it as namespace/name:port");
        }
        return parsed.map(Source::Prometheus).into_iter().collect();
    }
    let mut sources: Vec<_> = gcp::find(cluster)
        .await
        .map(Source::CloudMonitoring)
        .into_iter()
        .collect();
    sources.extend(find(cluster).await.map(Source::Prometheus));
    sources
}

/// A Prometheus found in the cluster.
async fn find(cluster: &Cluster) -> Option<Prometheus> {
    // Held while looking, so charts opening together share one search.
    let mut found = cluster.prometheus.lock().await;
    if let Some((when, found)) = &*found
        && when.elapsed() < LOOK_AGAIN
    {
        return found.clone();
    }
    let looked = look(cluster).await;
    *found = Some((Instant::now(), looked.clone()));
    looked
}

async fn look(cluster: &Cluster) -> Option<Prometheus> {
    // Somebody who may only see some namespaces can still name it in the settings.
    let services = cluster.get("/api/v1/services").await.ok()?;
    let mut candidates: Vec<_> = services["items"]
        .as_array()?
        .iter()
        .filter_map(candidate)
        .collect();
    candidates.sort_by_key(|(rank, _)| *rank);
    for (_, candidate) in candidates.into_iter().take(4) {
        let answer = cluster.get(&candidate.path("query?query=time()")).await;
        if answer.is_ok_and(|answer| answer["status"] == "success") {
            return Some(candidate);
        }
    }
    None
}

/// A service that looks like Prometheus itself, ranked by how sure that is, lowest first.
fn candidate(service: &Value) -> Option<(u8, Prometheus)> {
    let metadata = &service["metadata"];
    let name = metadata["name"].as_str()?;
    let label = |key: &str| metadata["labels"][key].as_str();
    // Its neighbours often carry its name too.
    const NOT_IT: [&str; 9] = [
        "alertmanager",
        "operator",
        "pushgateway",
        "exporter",
        "kube-state",
        "adapter",
        "blackbox",
        "kubelet",
        "grafana",
    ];
    if NOT_IT.iter().any(|part| name.contains(part)) {
        return None;
    }
    let component = label("app.kubernetes.io/component").or(label("component"));
    let rank = if label("operated-prometheus") == Some("true") {
        0
    } else if label("app.kubernetes.io/name") == Some("prometheus")
        && component.is_none_or(|component| matches!(component, "server" | "prometheus"))
    {
        1
    } else if matches!(name, "prometheus" | "prometheus-server" | "prometheus-k8s")
        || name.ends_with("-prometheus")
    {
        2
    } else {
        return None;
    };
    let ports = service["spec"]["ports"].as_array()?;
    let port = ports
        .iter()
        .find(|port| {
            matches!(port["name"].as_str(), Some("web" | "http-web" | "http"))
                || port["port"] == 9090
        })
        .or(match ports.as_slice() {
            [only] => Some(only),
            _ => None,
        })?;
    let port = match port["name"].as_str().filter(|name| !name.is_empty()) {
        Some(name) => name.to_string(),
        None => port["port"].as_u64()?.to_string(),
    };
    Some((
        rank,
        Prometheus {
            namespace: metadata["namespace"].as_str()?.into(),
            service: name.into(),
            port,
        },
    ))
}

/// Sends usage from Prometheus until nobody listens. Answers `false` straight away, having sent
/// nothing, when Prometheus has no usage for the object, so it can be measured another way.
pub async fn follow(
    cluster: &Cluster,
    source: &Source,
    object: &ObjectRef,
    range: i64,
    events: &mpsc::Sender<Event>,
) -> bool {
    let range = range.clamp(300, 30 * 86_400);
    let step = (range / POINTS).max(source.finest_step());
    let mut first = true;
    loop {
        let event = match usage(cluster, source, object, range, step).await {
            Ok(Some(snapshot)) => Event::Metrics(snapshot),
            Err(error) if first => {
                if let Source::CloudMonitoring(_) = source {
                    gcp::failed(cluster, &error.message).await;
                }
                return false;
            }
            Ok(None) if first => return false,
            Ok(None) => Event::Metrics(MetricsSnapshot {
                unavailable: Some(format!("{} has no usage for this lately.", source.name())),
                source: Some(source.name()),
                ..MetricsSnapshot::default()
            }),
            Err(error) => Event::Failed(error),
        };
        first = false;
        if events.send(event).await.is_err() {
            return true;
        }
        tokio::select! {
            () = sleep(Duration::from_secs(step.clamp(30, 300) as u64)) => {}
            () = events.closed() => return true,
        }
    }
}

async fn usage(
    cluster: &Cluster,
    source: &Source,
    object: &ObjectRef,
    range: i64,
    step: i64,
) -> Result<Option<MetricsSnapshot>, ServiceError> {
    let (pods, _) = cluster.pods_and_selector(object).await?;
    let names: Vec<_> = pods
        .iter()
        .filter_map(|pod| pod.metadata.name.as_deref())
        .collect();
    let Some(pods_pattern) = pods_pattern(&object.kind, &object.name, &names) else {
        return Ok(None);
    };
    let running: Vec<_> = pods
        .iter()
        .filter(|pod| pod.data["status"]["phase"] == "Running")
        .collect();
    let (cpu, memory) = source.queries(&object.namespace, &pods_pattern, step);
    // Whole steps, so points stay where they were from one answer to the next.
    let end = Timestamp::now().as_second() / step * step;
    let start = end - range / step * step;
    let ask = |query: String| async move {
        source
            .range(cluster, &query, start, end, step)
            .await
            .and_then(|answer| series(&answer))
    };
    let allotted = source.allotted_queries(&object.namespace, &pods_pattern);
    // Without them the charts show what is allotted now, as they would without history.
    let allotted = async {
        let asked = allotted.map(&ask);
        futures::future::try_join_all(asked).await.ok()
    };
    let (usage, allotted) = futures::join!(
        async { futures::try_join!(ask(cpu), ask(memory)) },
        allotted
    );
    let (cpu, memory) = usage?;
    let samples = combine(cpu, memory, allotted);
    if samples.is_empty() {
        return Ok(None);
    }
    Ok(Some(MetricsSnapshot {
        samples,
        source: Some(source.name()),
        ..requests_and_limits(&running)
    }))
}

/// A regular expression for the object's pods, past ones included, from how their names are
/// made. Kinds that name them some other way get the pods there are now.
fn pods_pattern(kind: &KindId, name: &str, pods: &[&str]) -> Option<String> {
    // What a ReplicaSet's hash and generated names are made from.
    const MADE: &str = "[bcdfghjklmnpqrstvwxz2456789]";
    let name = literal(name);
    let pattern = match (&*kind.group, &*kind.plural) {
        ("", "pods") => name,
        ("apps", "deployments") => format!("{name}-{MADE}{{1,10}}-{MADE}{{5}}"),
        ("apps", "replicasets" | "daemonsets") | ("batch", "jobs") => {
            format!("{name}-{MADE}{{5}}")
        }
        ("apps", "statefulsets") => format!("{name}-[0-9]+"),
        // Scheduled runs are named for their minute; runs started by hand get a suffix.
        ("batch", "cronjobs") => format!("{name}-([0-9]+|manual-{MADE}{{5}})-{MADE}{{5}}"),
        _ if pods.is_empty() => return None,
        _ => pods
            .iter()
            .map(|pod| literal(pod))
            .collect::<Vec<_>>()
            .join("|"),
    };
    Some(pattern)
}

/// The sum of `set` over `containers`, which it is part of, where every one of them has it; -1
/// where some don't, as then there is no total; and nothing where nothing is known. Zero counts as
/// left out, which is how GKE may report a limit that isn't set.
fn allotted(set: &str, containers: &str) -> String {
    let set = format!("({set} > 0)");
    format!(
        "(sum({set}) and (count({set}) == count({containers}))) or (count({containers}) * 0 - 1)"
    )
}

/// A name as it matches itself in a PromQL regular expression. Names hold only letters, digits,
/// `-` and `.`, and the dot needs escaping twice: once for the string and once for the pattern.
fn literal(name: &str) -> String {
    name.replace('.', r"\\.")
}

/// The points of the one series a `sum` answers with, by time.
fn series(answer: &Value) -> Result<BTreeMap<i64, f64>, ServiceError> {
    if answer["status"] != "success" {
        let reason = answer["error"]
            .as_str()
            .unwrap_or("it answered with an error");
        return Err(ServiceError::new(
            ErrorKind::Other,
            format!("Prometheus couldn't say: {reason}"),
        ));
    }
    let points = answer["data"]["result"]
        .as_array()
        .and_then(|result| result.first())
        .and_then(|series| series["values"].as_array());
    Ok(points
        .into_iter()
        .flatten()
        .filter_map(|point| {
            let time = point[0].as_f64()? as i64;
            let value: f64 = point[1].as_str()?.parse().ok()?;
            value.is_finite().then_some((time, value))
        })
        .collect())
}

/// The moments both were measured, with what was allotted then, as [`allotted`] answers. A
/// source that knows nothing of what was allotted, at any time, leaves it out.
fn combine(
    cpu: BTreeMap<i64, f64>,
    memory: BTreeMap<i64, f64>,
    allotted: Option<Vec<BTreeMap<i64, f64>>>,
) -> Vec<Sample> {
    let allotted = allotted.filter(|series| series.iter().any(|points| !points.is_empty()));
    cpu.into_iter()
        .filter_map(|(time, cpu)| {
            let memory = *memory.get(&time)?;
            let at = |which: usize| {
                let series = allotted.as_ref()?;
                series[which]
                    .get(&time)
                    .copied()
                    .filter(|value| *value >= 0.)
            };
            let allotted = allotted.as_ref().map(|_| Allotted {
                cpu_request: at(0),
                cpu_limit: at(1),
                memory_request: at(2),
                memory_limit: at(3),
            });
            Some(Sample {
                time,
                cpu,
                memory,
                allotted,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn named_services_are_read_with_or_without_a_port() {
        let named = |text| Prometheus::parse(text).map(|found| found.path("query"));
        assert_eq!(
            named("monitoring/prometheus-operated"),
            Some(
                "/api/v1/namespaces/monitoring/services/prometheus-operated:9090/proxy/api/v1/query"
                    .into()
            )
        );
        assert_eq!(
            named(" obs/prom:web "),
            Some("/api/v1/namespaces/obs/services/prom:web/proxy/api/v1/query".into())
        );
        assert_eq!(named("prometheus"), None);
        assert_eq!(named("a/b/c"), None);
        assert_eq!(named("ns/name?x=1"), None);
    }

    #[test]
    fn prometheus_is_told_apart_from_its_neighbours() {
        let service = |name: &str, labels: Value, ports: Value| {
            json!({
                "metadata": { "name": name, "namespace": "monitoring", "labels": labels },
                "spec": { "ports": ports },
            })
        };
        let web = json!([{ "name": "web", "port": 9090 }, { "name": "reloader", "port": 8080 }]);
        let found = |service: Value| candidate(&service).map(|(rank, found)| (rank, found.port));

        assert_eq!(
            found(service(
                "prometheus-operated",
                json!({ "operated-prometheus": "true" }),
                web.clone()
            )),
            Some((0, "web".into()))
        );
        assert_eq!(
            found(service(
                "prometheus-server",
                json!({ "app.kubernetes.io/name": "prometheus", "app.kubernetes.io/component": "server" }),
                json!([{ "name": "", "port": 80 }])
            )),
            Some((1, "80".into()))
        );
        assert_eq!(
            found(service(
                "stack-kube-prom-prometheus",
                json!({}),
                json!([{ "name": "http-web", "port": 9090 }])
            )),
            Some((2, "http-web".into()))
        );
        for name in [
            "stack-kube-prom-alertmanager",
            "prometheus-node-exporter",
            "stack-kube-prom-operator",
        ] {
            assert_eq!(found(service(name, json!({}), web.clone())), None, "{name}");
        }
        assert_eq!(
            found(service(
                "prometheus-alerts",
                json!({ "app.kubernetes.io/name": "prometheus", "app.kubernetes.io/component": "alerts" }),
                web
            )),
            None
        );
    }

    #[test]
    fn pods_are_matched_past_and_present() {
        let pattern = |group: &str, resource: &str, name: &str| {
            pods_pattern(&KindId::new(group, "v1", resource), name, &["only-now"])
        };
        assert_eq!(
            pattern("apps", "deployments", "web.v2").as_deref(),
            Some(r"web\\.v2-[bcdfghjklmnpqrstvwxz2456789]{1,10}-[bcdfghjklmnpqrstvwxz2456789]{5}")
        );
        assert_eq!(
            pattern("apps", "statefulsets", "db").as_deref(),
            Some("db-[0-9]+")
        );
        assert_eq!(pattern("", "pods", "web-0").as_deref(), Some("web-0"));
        assert_eq!(
            pattern("example.com", "things", "x").as_deref(),
            Some("only-now")
        );
        assert_eq!(
            pods_pattern(&KindId::new("example.com", "v1", "things"), "x", &[]),
            None
        );
    }

    #[test]
    fn limits_are_asked_for_running_containers_and_left_out_when_one_has_none() {
        let prometheus = Source::Prometheus(Prometheus {
            namespace: "monitoring".into(),
            service: "prometheus".into(),
            port: "9090".into(),
        });
        let [cpu_request, cpu_limit, memory_request, memory_limit] =
            prometheus.allotted_queries("shop", "web-.*");
        let pods = r#"namespace="shop",pod=~"web-.*""#;
        let running = format!(
            r#"(max by (namespace, pod) (kube_pod_status_phase{{{pods},phase="Running"}}) == 1)"#
        );
        let set = format!(
            r#"(max by (namespace, pod, container) (kube_pod_container_resource_limits{{{pods},resource="cpu"}}) * on (namespace, pod) group_left () {running} > 0)"#
        );
        let all = format!(
            "max by (namespace, pod, container) (kube_pod_container_info{{{pods}}}) * on (namespace, pod) group_left () {running}"
        );
        assert_eq!(
            cpu_limit,
            format!("(sum({set}) and (count({set}) == count({all}))) or (count({all}) * 0 - 1)")
        );
        assert!(cpu_request.contains(
            r#"kube_pod_container_resource_requests{namespace="shop",pod=~"web-.*",resource="cpu"}"#
        ));
        assert!(
            memory_request
                .contains(r#"resource_requests{namespace="shop",pod=~"web-.*",resource="memory"}"#)
        );
        assert!(
            memory_limit
                .contains(r#"resource_limits{namespace="shop",pod=~"web-.*",resource="memory"}"#)
        );

        let gke = Source::CloudMonitoring(Gke {
            project: "acme".into(),
            location: "us-east1".into(),
            cluster: "prod".into(),
        });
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
    fn answers_are_lined_up_by_time() {
        let answer = |values: Value| {
            json!({ "status": "success", "data": { "resultType": "matrix", "result": [
                { "metric": {}, "values": values }
            ] } })
        };
        let cpu = series(&answer(json!([
            [100, "0.5"],
            [115.0, "0.25"],
            [130, "NaN"]
        ])))
        .unwrap();
        let memory = series(&answer(json!([[115, "2048"], [130, "4096"]]))).unwrap();
        assert_eq!(
            combine(cpu.clone(), memory.clone(), None),
            vec![Sample {
                time: 115,
                cpu: 0.25,
                memory: 2048.,
                allotted: None,
            }]
        );
        // A source with no history of limits is as one that wasn't asked.
        let nothing = vec![BTreeMap::new(); 4];
        assert_eq!(
            combine(cpu.clone(), memory.clone(), Some(nothing))[0].allotted,
            None
        );
        // -1 is a limit some container leaves out.
        let points = |values: &[(i64, f64)]| values.iter().copied().collect::<BTreeMap<_, _>>();
        let allotted = vec![
            points(&[(115, 0.5)]),
            points(&[(115, -1.)]),
            points(&[]),
            points(&[(115, 4096.)]),
        ];
        assert_eq!(
            combine(cpu, memory, Some(allotted))[0].allotted,
            Some(Allotted {
                cpu_request: Some(0.5),
                cpu_limit: None,
                memory_request: None,
                memory_limit: Some(4096.),
            })
        );
        let none = json!({ "status": "success", "data": { "resultType": "matrix", "result": [] } });
        assert!(series(&none).unwrap().is_empty());
        let failed = json!({ "status": "error", "error": "parse error" });
        assert!(series(&failed).unwrap_err().message.contains("parse error"));
    }
}
