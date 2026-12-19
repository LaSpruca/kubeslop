//! Usage history from a Prometheus in the cluster. It is reached through the API server's
//! proxy, so it needs nothing beyond what kubeconfig already allows, and it remembers usage from
//! before anybody looked.

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use jiff::Timestamp;
use serde_json::Value;
use services_api::{ErrorKind, Event, KindId, MetricsSnapshot, ObjectRef, Sample, ServiceError};
use tokio::{sync::mpsc, time::sleep};

use crate::{
    cluster::Cluster,
    streams::{query_value, requests_and_limits},
};

/// How long a search for Prometheus is trusted, found or not.
const LOOK_AGAIN: Duration = Duration::from_secs(300);
/// About this many points across a chart, whatever its range.
const POINTS: i64 = 240;
/// The fewest seconds between points: Prometheus seldom scrapes more often.
const FINEST_STEP: i64 = 15;
/// A rate needs a few scrapes inside its window to mean anything.
const SHORTEST_WINDOW: i64 = 120;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prometheus {
    namespace: String,
    service: String,
    /// A port's name or number.
    port: String,
}

/// The last search for Prometheus, and when it was made.
pub type Found = tokio::sync::Mutex<Option<(Instant, Option<Prometheus>)>>;

impl Prometheus {
    pub fn name(&self) -> String {
        format!("{}/{}", self.namespace, self.service)
    }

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

/// The Prometheus to ask: the one named, unless that says `off`, or else one found in the
/// cluster.
pub async fn find(cluster: &Cluster, named: Option<&str>) -> Option<Prometheus> {
    if let Some(named) = named.map(str::trim).filter(|named| !named.is_empty()) {
        if named.eq_ignore_ascii_case("off") {
            return None;
        }
        let parsed = Prometheus::parse(named);
        if parsed.is_none() {
            log::warn!("{named:?} isn't a Prometheus service; write it as namespace/name:port");
        }
        return parsed;
    }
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
    prometheus: &Prometheus,
    object: &ObjectRef,
    range: i64,
    events: &mpsc::Sender<Event>,
) -> bool {
    let range = range.clamp(300, 30 * 86_400);
    let step = (range / POINTS).max(FINEST_STEP);
    let mut first = true;
    loop {
        let event = match usage(cluster, prometheus, object, range, step).await {
            Ok(Some(snapshot)) => Event::Metrics(snapshot),
            Ok(None) | Err(_) if first => return false,
            Ok(None) => Event::Metrics(MetricsSnapshot {
                unavailable: Some("Prometheus has no usage for this lately.".into()),
                prometheus: Some(prometheus.name()),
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
    prometheus: &Prometheus,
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
    let containers = format!(
        r#"namespace="{}",pod=~"{pods_pattern}",container!="",container!="POD""#,
        object.namespace
    );
    let window = step.max(SHORTEST_WINDOW);
    let cpu = format!("sum(rate(container_cpu_usage_seconds_total{{{containers}}}[{window}s]))");
    let memory = format!("sum(container_memory_working_set_bytes{{{containers}}})");
    // Whole steps, so points stay where they were from one answer to the next.
    let end = Timestamp::now().as_second() / step * step;
    let start = end - range / step * step;
    let ask = |query: String| async move {
        let path = prometheus.path(&format!(
            "query_range?query={}&start={start}&end={end}&step={step}",
            query_value(&query)
        ));
        cluster.get(&path).await.and_then(|answer| series(&answer))
    };
    let (cpu, memory) = futures::try_join!(ask(cpu), ask(memory))?;
    let samples = combine(cpu, memory);
    if samples.is_empty() {
        return Ok(None);
    }
    Ok(Some(MetricsSnapshot {
        samples,
        prometheus: Some(prometheus.name()),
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

/// The moments both were measured.
fn combine(cpu: BTreeMap<i64, f64>, memory: BTreeMap<i64, f64>) -> Vec<Sample> {
    cpu.into_iter()
        .filter_map(|(time, cpu)| {
            let memory = *memory.get(&time)?;
            Some(Sample { time, cpu, memory })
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
            combine(cpu, memory),
            vec![Sample {
                time: 115,
                cpu: 0.25,
                memory: 2048.
            }]
        );
        let none = json!({ "status": "success", "data": { "resultType": "matrix", "result": [] } });
        assert!(series(&none).unwrap().is_empty());
        let failed = json!({ "status": "error", "error": "parse error" });
        assert!(series(&failed).unwrap_err().message.contains("parse error"));
    }
}
