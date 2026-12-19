//! Turns whole objects into the little that a table or an overview shows.

use std::{collections::BTreeMap, sync::Arc};

use jiff::Timestamp;
use serde_json::{Map, Value};
use services_api::{
    Column, Condition, Container, ContextId, Kind, KindId, ObjectDetail, ObjectRef, Row, Status,
    Tone,
};

use crate::json_path;

/// A column of a custom resource, as its definition declares it.
#[derive(Clone, Debug)]
pub struct PrinterColumn {
    pub column: Column,
    pub path: String,
    pub is_date: bool,
}

#[derive(Clone, Debug)]
pub struct Projector {
    pub context: ContextId,
    pub kind: Kind,
    pub printer: Vec<PrinterColumn>,
}

const LAST_APPLIED: &str = "kubectl.kubernetes.io/last-applied-configuration";

/// Metadata the API server manages, which would only be noise in the editor.
const MANAGED: [&str; 8] = [
    "managedFields",
    "uid",
    "resourceVersion",
    "generation",
    "creationTimestamp",
    "selfLink",
    "deletionTimestamp",
    "deletionGracePeriodSeconds",
];

fn text<'a>(value: &'a Value, pointer: &str) -> &'a str {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn number(value: &Value, pointer: &str) -> Option<u32> {
    value.pointer(pointer)?.as_u64()?.try_into().ok()
}

fn items<'a>(value: &'a Value, pointer: &str) -> &'a [Value] {
    value
        .pointer(pointer)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn seconds(text: &str) -> Option<i64> {
    text.parse::<Timestamp>().ok().map(|time| time.as_second())
}

fn joined<'a>(values: impl IntoIterator<Item = &'a str>) -> String {
    let mut unique: Vec<&str> = Vec::new();
    for value in values {
        if !value.is_empty() && !unique.contains(&value) {
            unique.push(value);
        }
    }
    unique.join(", ")
}

fn keys(value: &Value, pointer: &str) -> Vec<String> {
    value
        .pointer(pointer)
        .and_then(Value::as_object)
        .map(|fields| fields.keys().cloned().collect())
        .unwrap_or_default()
}

impl Projector {
    pub fn columns(&self) -> Vec<Column> {
        if self.kind.custom {
            return self
                .printer
                .iter()
                .map(|column| column.column.clone())
                .collect();
        }
        let columns: &[&str] = match (&*self.kind.id.group, &*self.kind.id.plural) {
            ("", "nodes") => &["Roles", "Version", "Internal IP"],
            ("", "events") => &["Reason", "Object", "Message", "Count"],
            ("", "pods") => &["Restarts", "Node", "IP"],
            ("apps", "replicasets") => &["Revision", "Images"],
            ("apps", _) | ("batch", "jobs") => &["Images"],
            ("batch", "cronjobs") => &["Schedule", "Last run"],
            ("", "services") => &["Type", "Cluster IP", "External IP", "Ports"],
            ("networking.k8s.io", "ingresses") => &["Class", "Hosts", "Address"],
            ("", "configmaps") => &["Keys"],
            ("", "secrets") => &["Type", "Keys"],
            ("", "persistentvolumeclaims") => &["Capacity", "Access", "Storage class"],
            ("", "persistentvolumes") => &["Capacity", "Access", "Claim", "Storage class"],
            ("storage.k8s.io", "storageclasses") => &["Provisioner", "Reclaim policy"],
            ("autoscaling", "horizontalpodautoscalers") => &["Target", "Replicas", "Min", "Max"],
            ("policy", "poddisruptionbudgets") => {
                &["Min available", "Max unavailable", "Disruptions allowed"]
            }
            ("rbac.authorization.k8s.io", "rolebindings" | "clusterrolebindings") => {
                &["Role", "Subjects"]
            }
            _ => &[],
        };
        columns
            .iter()
            .map(|name| match *name {
                "Restarts"
                | "Count"
                | "Revision"
                | "Replicas"
                | "Min"
                | "Max"
                | "Disruptions allowed" => Column::number(name),
                name => Column::text(name),
            })
            .collect()
    }

    fn cells(&self, object: &Value) -> Vec<String> {
        if self.kind.custom {
            return self
                .printer
                .iter()
                .map(|column| {
                    let found = json_path::select(object, &column.path);
                    let text = found
                        .into_iter()
                        .map(json_path::text)
                        .collect::<Vec<_>>()
                        .join(", ");
                    if column.is_date {
                        text.split('T').next().unwrap_or_default().into()
                    } else {
                        text
                    }
                })
                .collect();
        }
        let at = |pointer: &str| text(object, pointer).to_string();
        let count = |pointer: &str| {
            number(object, pointer)
                .map(|n| n.to_string())
                .unwrap_or_default()
        };
        let any = |pointer: &str| {
            object
                .pointer(pointer)
                .map(json_path::text)
                .unwrap_or_default()
        };
        let images = || {
            let spec = pod_spec(&self.kind.id, object);
            vec![joined(
                items(spec, "/containers")
                    .iter()
                    .map(|container| text(container, "/image")),
            )]
        };
        let access = || {
            let modes = items(object, "/spec/accessModes")
                .iter()
                .filter_map(Value::as_str);
            modes.collect::<Vec<_>>().join(", ")
        };
        match (&*self.kind.id.group, &*self.kind.id.plural) {
            ("", "nodes") => {
                let mut roles: Vec<_> = keys(object, "/metadata/labels")
                    .into_iter()
                    .filter_map(|key| {
                        key.strip_prefix("node-role.kubernetes.io/")
                            .map(String::from)
                    })
                    .collect();
                roles.sort();
                let address = items(object, "/status/addresses")
                    .iter()
                    .find(|address| address["type"] == "InternalIP")
                    .map(|address| text(address, "/address").to_string());
                vec![
                    roles.join(", "),
                    at("/status/nodeInfo/kubeletVersion"),
                    address.unwrap_or_default(),
                ]
            }
            ("", "events") => {
                let count = number(object, "/series/count")
                    .or(number(object, "/count"))
                    .unwrap_or(1);
                vec![
                    at("/reason"),
                    format!(
                        "{}/{}",
                        at("/involvedObject/kind"),
                        at("/involvedObject/name")
                    ),
                    at("/message"),
                    count.to_string(),
                ]
            }
            ("", "pods") => {
                let restarts: u32 = items(object, "/status/containerStatuses")
                    .iter()
                    .filter_map(|status| number(status, "/restartCount"))
                    .sum();
                vec![
                    restarts.to_string(),
                    at("/spec/nodeName"),
                    at("/status/podIP"),
                ]
            }
            ("apps", "replicasets") => {
                let revision =
                    &object["metadata"]["annotations"]["deployment.kubernetes.io/revision"];
                let mut cells = vec![json_path::text(revision)];
                cells.extend(images());
                cells
            }
            ("apps", "controllerrevisions") => Vec::new(),
            ("apps", _) | ("batch", "jobs") => images(),
            ("batch", "cronjobs") => {
                let last = at("/status/lastScheduleTime")
                    .replace('T', " ")
                    .replace('Z', " UTC");
                vec![at("/spec/schedule"), last]
            }
            ("", "services") => {
                let external =
                    items(object, "/status/loadBalancer/ingress")
                        .iter()
                        .map(|ingress| match text(ingress, "/ip") {
                            "" => text(ingress, "/hostname"),
                            ip => ip,
                        });
                let ports = items(object, "/spec/ports").iter().map(|port| {
                    let target = json_path::text(&port["port"]);
                    match number(port, "/nodePort") {
                        Some(node) => format!("{target}:{node}/{}", text(port, "/protocol")),
                        None => format!("{target}/{}", text(port, "/protocol")),
                    }
                });
                vec![
                    at("/spec/type"),
                    at("/spec/clusterIP"),
                    joined(external),
                    ports.collect::<Vec<_>>().join(", "),
                ]
            }
            ("networking.k8s.io", "ingresses") => {
                let address = items(object, "/status/loadBalancer/ingress")
                    .iter()
                    .map(|ingress| match text(ingress, "/ip") {
                        "" => text(ingress, "/hostname"),
                        ip => ip,
                    });
                let hosts = items(object, "/spec/rules")
                    .iter()
                    .map(|rule| text(rule, "/host"));
                vec![at("/spec/ingressClassName"), joined(hosts), joined(address)]
            }
            ("", "configmaps") => {
                vec![(keys(object, "/data").len() + keys(object, "/binaryData").len()).to_string()]
            }
            ("", "secrets") => vec![at("/type"), keys(object, "/data").len().to_string()],
            ("", "persistentvolumeclaims") => {
                vec![
                    at("/status/capacity/storage"),
                    access(),
                    at("/spec/storageClassName"),
                ]
            }
            ("", "persistentvolumes") => {
                let claim = match text(object, "/spec/claimRef/name") {
                    "" => String::new(),
                    name => format!("{}/{name}", text(object, "/spec/claimRef/namespace")),
                };
                vec![
                    at("/spec/capacity/storage"),
                    access(),
                    claim,
                    at("/spec/storageClassName"),
                ]
            }
            ("storage.k8s.io", "storageclasses") => vec![at("/provisioner"), at("/reclaimPolicy")],
            ("autoscaling", "horizontalpodautoscalers") => vec![
                format!(
                    "{}/{}",
                    at("/spec/scaleTargetRef/kind"),
                    at("/spec/scaleTargetRef/name")
                ),
                count("/status/currentReplicas"),
                count("/spec/minReplicas"),
                count("/spec/maxReplicas"),
            ],
            ("policy", "poddisruptionbudgets") => vec![
                any("/spec/minAvailable"),
                any("/spec/maxUnavailable"),
                count("/status/disruptionsAllowed"),
            ],
            ("rbac.authorization.k8s.io", "rolebindings" | "clusterrolebindings") => {
                let subjects = items(object, "/subjects")
                    .iter()
                    .map(|subject| text(subject, "/name"));
                vec![at("/roleRef/name"), joined(subjects)]
            }
            _ => Vec::new(),
        }
    }

    pub fn object_ref(&self, object: &Value) -> ObjectRef {
        ObjectRef {
            context: self.context.clone(),
            kind: self.kind.id.clone(),
            kind_name: self.kind.name.clone(),
            namespace: text(object, "/metadata/namespace").into(),
            name: text(object, "/metadata/name").into(),
        }
    }

    pub fn row(&self, object: &Value) -> Row {
        let reference = self.object_ref(object);
        let id = &self.kind.id;
        let created = if id.is("", "events") {
            // When it last happened, which is what people look for in events.
            [
                "/series/lastObservedTime",
                "/lastTimestamp",
                "/eventTime",
                "/metadata/creationTimestamp",
            ]
            .iter()
            .find_map(|pointer| seconds(text(object, pointer)))
        } else {
            seconds(text(object, "/metadata/creationTimestamp"))
        };
        Row {
            uid: text(object, "/metadata/uid").into(),
            status: status(id, object),
            created: created.unwrap_or_default(),
            pods: pods(id, object),
            system: is_system(&reference, object),
            cells: self.cells(object),
            object: reference,
        }
    }

    pub fn detail(&self, object: &Value, kinds: &[Kind]) -> ObjectDetail {
        let id = &self.kind.id;
        let strings = |pointer: &str| -> BTreeMap<String, String> {
            let fields = object.pointer(pointer).and_then(Value::as_object);
            fields
                .into_iter()
                .flatten()
                .map(|(key, value)| (key.clone(), json_path::text(value)))
                .collect()
        };
        let mut annotations = strings("/metadata/annotations");
        annotations.remove(LAST_APPLIED);
        let row = self.row(object);
        let owners = items(object, "/metadata/ownerReferences")
            .iter()
            .filter_map(|owner| {
                let group = text(owner, "/apiVersion")
                    .rsplit_once('/')
                    .map_or("", |(group, _)| group);
                let kind = kinds
                    .iter()
                    .find(|kind| &*kind.name == text(owner, "/kind") && &*kind.id.group == group)?;
                Some(ObjectRef {
                    context: self.context.clone(),
                    kind: kind.id.clone(),
                    kind_name: kind.name.clone(),
                    namespace: if kind.namespaced {
                        row.object.namespace.clone()
                    } else {
                        "".into()
                    },
                    name: text(owner, "/name").into(),
                })
            })
            .collect();
        let is_secret_like = id.is("", "secrets") || id.is("", "configmaps");
        let mut data_keys = Vec::new();
        if is_secret_like {
            data_keys.extend(keys(object, "/data"));
            data_keys.extend(keys(object, "/binaryData"));
        }
        ObjectDetail {
            columns: self.columns(),
            resource_version: text(object, "/metadata/resourceVersion").into(),
            manifest: manifest(object),
            labels: strings("/metadata/labels"),
            annotations,
            conditions: conditions(object),
            containers: containers(id, object),
            owners,
            pod_selector: pod_selector(id, object),
            replicas: id
                .scalable()
                .then(|| number(object, "/spec/replicas").unwrap_or(1)),
            suspended: matches!((&*id.group, &*id.plural), ("batch", "cronjobs" | "jobs"))
                .then(|| object["spec"]["suspend"] == Value::Bool(true)),
            unschedulable: id
                .is("", "nodes")
                .then(|| object["spec"]["unschedulable"] == Value::Bool(true)),
            data_keys,
            facts: facts(id, object),
            row,
        }
    }
}

fn facts(id: &KindId, object: &Value) -> Vec<(String, String)> {
    let pointers: &[(&str, &str)] = match (&*id.group, &*id.plural) {
        ("", "pods") => &[
            ("Service account", "/spec/serviceAccountName"),
            ("Quality of service", "/status/qosClass"),
            ("Restart policy", "/spec/restartPolicy"),
            ("Priority class", "/spec/priorityClassName"),
        ],
        ("apps", "deployments") => &[("Update strategy", "/spec/strategy/type")],
        ("apps", "statefulsets" | "daemonsets") => {
            &[("Update strategy", "/spec/updateStrategy/type")]
        }
        ("batch", "cronjobs") => &[
            ("Time zone", "/spec/timeZone"),
            ("Concurrency", "/spec/concurrencyPolicy"),
        ],
        ("", "nodes") => &[
            ("Operating system", "/status/nodeInfo/osImage"),
            ("Architecture", "/status/nodeInfo/architecture"),
            (
                "Container runtime",
                "/status/nodeInfo/containerRuntimeVersion",
            ),
            ("Allocatable CPU", "/status/allocatable/cpu"),
            ("Allocatable memory", "/status/allocatable/memory"),
            ("Allocatable pods", "/status/allocatable/pods"),
        ],
        _ => &[],
    };
    pointers
        .iter()
        .filter_map(|(name, pointer)| {
            let value = object.pointer(pointer).map(json_path::text)?;
            (!value.is_empty()).then(|| (name.to_string(), value))
        })
        .collect()
}

fn conditions(object: &Value) -> Vec<Condition> {
    items(object, "/status/conditions")
        .iter()
        .filter(|condition| condition["type"].is_string())
        .map(|condition| {
            let name = text(condition, "/type");
            let holds = condition["status"] == "True";
            let since = ["/lastTransitionTime", "/lastUpdateTime", "/lastProbeTime"]
                .iter()
                .find_map(|pointer| seconds(text(condition, pointer)));
            // Some conditions report trouble rather than health.
            let bad = [
                "Pressure",
                "Failure",
                "Failed",
                "Unavailable",
                "Degraded",
                "Stalled",
            ]
            .iter()
            .any(|word| name.contains(word));
            let tone = match condition["status"].as_str() {
                Some("Unknown") => Tone::Warning,
                _ if holds != bad => Tone::Good,
                _ if bad => Tone::Error,
                _ => Tone::Warning,
            };
            Condition {
                name: name.into(),
                holds,
                tone,
                reason: text(condition, "/reason").into(),
                message: text(condition, "/message").into(),
                since: since.unwrap_or_default(),
            }
        })
        .collect()
}

static NOTHING: Value = Value::Null;

pub fn pod_spec<'a>(id: &KindId, object: &'a Value) -> &'a Value {
    let pointer = match (&*id.group, &*id.plural) {
        ("", "pods") => "/spec",
        ("batch", "cronjobs") => "/spec/jobTemplate/spec/template/spec",
        ("apps", _) | ("batch", "jobs") => "/spec/template/spec",
        _ => return &NOTHING,
    };
    object.pointer(pointer).unwrap_or(&NOTHING)
}

fn containers(id: &KindId, object: &Value) -> Vec<Container> {
    let spec = pod_spec(id, object);
    let mut containers = Vec::new();
    for (list, statuses, init) in [
        ("/containers", "/status/containerStatuses", false),
        ("/initContainers", "/status/initContainerStatuses", true),
    ] {
        for container in items(spec, list) {
            let name = text(container, "/name");
            let status = items(object, statuses)
                .iter()
                .find(|status| text(status, "/name") == name);
            let amount = |pointer: &str| quantity(text_or_number(container, pointer)?.as_str());
            let ports = items(container, "/ports").iter().map(|port| {
                let number = json_path::text(&port["containerPort"]);
                let protocol = port["protocol"].as_str().unwrap_or("TCP");
                match text(port, "/name") {
                    "" => format!("{number}/{protocol}"),
                    name => format!("{name} {number}/{protocol}"),
                }
            });
            containers.push(Container {
                name: name.into(),
                image: text(container, "/image").into(),
                init,
                status: status.map(container_status),
                restarts: status
                    .and_then(|status| number(status, "/restartCount"))
                    .unwrap_or(0),
                ports: ports.collect(),
                cpu_request: amount("/resources/requests/cpu"),
                cpu_limit: amount("/resources/limits/cpu"),
                memory_request: amount("/resources/requests/memory"),
                memory_limit: amount("/resources/limits/memory"),
            });
        }
    }
    containers
}

fn text_or_number(value: &Value, pointer: &str) -> Option<String> {
    value.pointer(pointer).map(json_path::text)
}

fn container_status(status: &Value) -> Status {
    let state = &status["state"];
    if state["running"].is_object() {
        return match status["ready"].as_bool() {
            Some(true) => Status::new(Tone::Good, "Running"),
            _ => Status::new(Tone::Warning, "Not ready"),
        };
    }
    if state["terminated"].is_object() {
        let reason = text(state, "/terminated/reason");
        return match state["terminated"]["exitCode"].as_i64() {
            Some(0) => Status::new(Tone::Neutral, "Completed"),
            _ => Status::new(
                Tone::Error,
                if reason.is_empty() { "Failed" } else { reason },
            ),
        };
    }
    waiting(text(state, "/waiting/reason"))
}

fn waiting(reason: &str) -> Status {
    let tone = match reason {
        "" | "ContainerCreating" | "PodInitializing" => Tone::Warning,
        _ => Tone::Error,
    };
    Status::new(tone, if reason.is_empty() { "Waiting" } else { reason })
}

/// Parses amounts such as `250m`, `1.5Gi` and `2e3`.
pub fn quantity(text: &str) -> Option<f64> {
    let digits = text
        .find(|character: char| !matches!(character, '0'..='9' | '.' | '+' | '-'))
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(digits);
    let scale = match unit {
        "" => 1.,
        "n" => 1e-9,
        "u" => 1e-6,
        "m" => 1e-3,
        "k" => 1e3,
        "M" => 1e6,
        "G" => 1e9,
        "T" => 1e12,
        "P" => 1e15,
        "E" => 1e18,
        "Ki" => 1024.,
        "Mi" => 1_048_576.,
        "Gi" => 1_073_741_824.,
        "Ti" => 1_099_511_627_776.,
        "Pi" => 1_125_899_906_842_624.,
        "Ei" => 1_152_921_504_606_846_976.,
        // An exponent, as in 1e3.
        _ => return text.parse().ok(),
    };
    Some(number.parse::<f64>().ok()? * scale)
}

/// Selects what carries the labels in `object`'s metadata, as objects made from a template do.
pub fn labels_selector(object: &Value) -> Option<String> {
    let parts: Vec<_> = object["metadata"]["labels"]
        .as_object()?
        .iter()
        .map(|(key, value)| format!("{key}={}", json_path::text(value)))
        .collect();
    (!parts.is_empty()).then(|| parts.join(","))
}

pub fn pod_selector(id: &KindId, object: &Value) -> Option<String> {
    let equals = |fields: &Map<String, Value>| -> Vec<String> {
        fields
            .iter()
            .map(|(key, value)| format!("{key}={}", json_path::text(value)))
            .collect()
    };
    let parts = match (&*id.group, &*id.plural) {
        ("", "services") => equals(object["spec"]["selector"].as_object()?),
        ("apps", "deployments" | "statefulsets" | "daemonsets" | "replicasets")
        | ("batch", "jobs") => {
            let mut parts = object["spec"]["selector"]["matchLabels"]
                .as_object()
                .map(equals)
                .unwrap_or_default();
            for expression in items(object, "/spec/selector/matchExpressions") {
                let key = text(expression, "/key");
                let values: Vec<_> = items(expression, "/values")
                    .iter()
                    .filter_map(Value::as_str)
                    .collect();
                let values = values.join(",");
                parts.push(match text(expression, "/operator") {
                    "In" => format!("{key} in ({values})"),
                    "NotIn" => format!("{key} notin ({values})"),
                    "Exists" => key.into(),
                    "DoesNotExist" => format!("!{key}"),
                    _ => continue,
                });
            }
            parts
        }
        _ => return None,
    };
    // An empty selector would match every pod there is.
    (!parts.is_empty()).then(|| parts.join(","))
}

fn pods(id: &KindId, object: &Value) -> Option<(u32, u32)> {
    let at = |pointer: &str| number(object, pointer);
    match (&*id.group, &*id.plural) {
        ("apps", "deployments" | "statefulsets" | "replicasets") => Some((
            at("/status/readyReplicas").unwrap_or(0),
            at("/spec/replicas").unwrap_or(1),
        )),
        ("apps", "daemonsets") => Some((
            at("/status/numberReady").unwrap_or(0),
            at("/status/desiredNumberScheduled").unwrap_or(0),
        )),
        ("batch", "jobs") => Some((
            at("/status/succeeded").unwrap_or(0),
            at("/spec/completions").unwrap_or(1),
        )),
        _ => None,
    }
}

fn status(id: &KindId, object: &Value) -> Status {
    if !text(object, "/metadata/deletionTimestamp").is_empty() {
        return Status::new(Tone::Warning, "Terminating");
    }
    let phase = text(object, "/status/phase");
    match (&*id.group, &*id.plural) {
        ("", "pods") => pod_status(object),
        ("", "nodes") => {
            let ready = condition(object, "Ready");
            match (
                ready.map(|ready| text(ready, "/status")),
                &object["spec"]["unschedulable"],
            ) {
                (Some("True"), Value::Bool(true)) => Status::new(Tone::Warning, "Cordoned"),
                (Some("True"), _) => Status::new(Tone::Good, "Ready"),
                (Some("Unknown"), _) => Status::new(Tone::Error, "Unreachable"),
                _ => Status::new(Tone::Error, "Not ready"),
            }
        }
        ("", "events") => match text(object, "/type") {
            "Warning" => Status::new(Tone::Warning, "Warning"),
            kind => Status::new(Tone::Neutral, kind),
        },
        ("apps", "deployments" | "statefulsets" | "daemonsets" | "replicasets") => {
            workload_status(id, object)
        }
        ("batch", "jobs") => {
            let is = |name: &str| condition(object, name).is_some_and(|c| c["status"] == "True");
            if is("Complete") {
                Status::new(Tone::Good, "Complete")
            } else if is("Failed") {
                Status::new(Tone::Error, "Failed")
            } else if object["spec"]["suspend"] == Value::Bool(true) {
                Status::new(Tone::Neutral, "Suspended")
            } else {
                Status::new(Tone::Good, "Running")
            }
        }
        ("batch", "cronjobs") => match object["spec"]["suspend"] {
            Value::Bool(true) => Status::new(Tone::Neutral, "Suspended"),
            _ => Status::new(Tone::Neutral, "Scheduled"),
        },
        ("", "services") => {
            let waiting = text(object, "/spec/type") == "LoadBalancer"
                && items(object, "/status/loadBalancer/ingress").is_empty();
            if waiting {
                Status::new(Tone::Warning, "Waiting for an address")
            } else {
                Status::default()
            }
        }
        _ => {
            for pointer in ["/status/health/status", "/status/phase", "/status/state"] {
                let word = text(object, pointer);
                if !word.is_empty() {
                    return Status::new(tone_of(word), word);
                }
            }
            if !phase.is_empty() {
                return Status::new(tone_of(phase), phase);
            }
            for name in [
                "Ready",
                "Available",
                "Healthy",
                "Succeeded",
                "Accepted",
                "Established",
            ] {
                let Some(condition) = condition(object, name) else {
                    continue;
                };
                let reason = text(condition, "/reason");
                return match text(condition, "/status") {
                    "True" => Status::new(Tone::Good, name),
                    "False" if reason.is_empty() => {
                        Status::new(Tone::Error, &format!("Not {}", name.to_lowercase()))
                    }
                    "False" => Status::new(Tone::Error, reason),
                    _ => Status::new(Tone::Warning, "Unknown"),
                };
            }
            Status::default()
        }
    }
}

fn tone_of(word: &str) -> Tone {
    match word.to_lowercase().as_str() {
        "active" | "bound" | "available" | "ready" | "running" | "healthy" | "succeeded"
        | "complete" | "completed" | "synced" | "valid" | "issued" | "ok" => Tone::Good,
        "failed" | "error" | "lost" | "degraded" | "missing" | "unhealthy" | "invalid"
        | "errored" => Tone::Error,
        "pending" | "progressing" | "released" | "terminating" | "processing" | "unknown"
        | "provisioning" | "creating" | "updating" => Tone::Warning,
        _ => Tone::Neutral,
    }
}

fn condition<'a>(object: &'a Value, name: &str) -> Option<&'a Value> {
    items(object, "/status/conditions")
        .iter()
        .find(|condition| condition["type"] == name)
}

fn workload_status(id: &KindId, object: &Value) -> Status {
    let at = |pointer: &str| number(object, pointer).unwrap_or(0);
    let (ready, wanted) = pods(id, object).unwrap_or_default();
    let stuck = condition(object, "Progressing").is_some_and(|condition| {
        condition["status"] == "False" && condition["reason"] == "ProgressDeadlineExceeded"
    });
    let updated = match &*id.plural {
        "daemonsets" => at("/status/updatedNumberScheduled"),
        "replicasets" => wanted,
        _ => at("/status/updatedReplicas"),
    };
    let rolling = at("/status/observedGeneration") < at("/metadata/generation") || updated < wanted;
    if wanted == 0 {
        Status::new(
            Tone::Neutral,
            if id.is("apps", "daemonsets") {
                "No nodes match"
            } else {
                "Scaled to 0"
            },
        )
    } else if stuck {
        Status::new(Tone::Error, "Rollout stuck")
    } else if rolling {
        Status::new(Tone::Warning, "Updating")
    } else if ready >= wanted {
        Status::new(Tone::Good, "OK")
    } else if ready == 0 {
        Status::new(Tone::Error, "Unavailable")
    } else {
        Status::new(Tone::Warning, "Degraded")
    }
}

/// The reason kubectl would show: the first thing that is holding the pod back.
fn pod_status(object: &Value) -> Status {
    for status in items(object, "/status/initContainerStatuses") {
        let state = &status["state"];
        let failed = state["terminated"]["exitCode"]
            .as_i64()
            .is_some_and(|code| code != 0);
        let holding = !matches!(text(state, "/waiting/reason"), "" | "PodInitializing");
        if failed || holding {
            let status = container_status(status);
            return Status::new(status.tone, &format!("Init: {}", status.text));
        }
    }
    let reason = text(object, "/status/reason");
    match text(object, "/status/phase") {
        "Succeeded" => return Status::new(Tone::Neutral, "Completed"),
        "Failed" => {
            return Status::new(
                Tone::Error,
                if reason.is_empty() { "Failed" } else { reason },
            );
        }
        "Unknown" => return Status::new(Tone::Error, "Unknown"),
        _ => {}
    }
    let statuses = items(object, "/status/containerStatuses");
    if statuses.is_empty() {
        let scheduled = condition(object, "PodScheduled");
        return match scheduled.filter(|scheduled| scheduled["status"] == "False") {
            // Something holds it back on purpose until it has what it needs.
            Some(scheduled) if scheduled["reason"] == "SchedulingGated" => {
                Status::new(Tone::Neutral, "Held back")
            }
            Some(_) => Status::new(Tone::Error, "Can't be scheduled"),
            None => Status::new(Tone::Warning, "Pending"),
        };
    }
    statuses
        .iter()
        .map(container_status)
        // One finished container beside running ones isn't the state of the pod.
        .filter(|status| status.tone != Tone::Neutral)
        .min_by_key(|status| status.tone)
        .unwrap_or_else(|| Status::new(Tone::Neutral, "Completed"))
}

const SYSTEM_NAMESPACES: [&str; 4] = [
    "kube-system",
    "kube-public",
    "kube-node-lease",
    "local-path-storage",
];

fn is_system(object: &ObjectRef, value: &Value) -> bool {
    let system_namespace = |name: &str| {
        SYSTEM_NAMESPACES.contains(&name)
            || ["gke-", "gmp-", "openshift-"]
                .iter()
                .any(|prefix| name.starts_with(prefix))
    };
    let (namespace, name) = (&*object.namespace, &*object.name);
    if system_namespace(namespace) {
        return true;
    }
    match &*object.kind.plural {
        "namespaces" => system_namespace(name),
        "configmaps" => name == "kube-root-ca.crt",
        "serviceaccounts" => name == "default",
        "services" | "endpointslices" => namespace == "default" && name.starts_with("kubernetes"),
        "clusterroles" | "clusterrolebindings" | "roles" | "rolebindings" => {
            name.starts_with("system:")
                || value["metadata"]["labels"]["kubernetes.io/bootstrapping"] == "rbac-defaults"
        }
        _ => false,
    }
}

fn manifest(object: &Value) -> String {
    let mut shown = object.clone();
    if let Some(fields) = shown.as_object_mut() {
        fields.remove("status");
    }
    if let Some(metadata) = shown["metadata"].as_object_mut() {
        for field in MANAGED {
            metadata.remove(field);
        }
        if let Some(annotations) = metadata
            .get_mut("annotations")
            .and_then(Value::as_object_mut)
        {
            annotations.remove(LAST_APPLIED);
            if annotations.is_empty() {
                metadata.remove("annotations");
            }
        }
    }
    // Objects are stored with their fields in order of the alphabet. People look for the name.
    if let Some(metadata) = shown["metadata"].as_object_mut() {
        let mut ordered = Map::new();
        for field in ["name", "namespace", "labels", "annotations"] {
            if let Some(value) = metadata.shift_remove(field) {
                ordered.insert(field.into(), value);
            }
        }
        ordered.append(metadata);
        *metadata = ordered;
    }
    serde_yaml::to_string(&shown)
        .unwrap_or_else(|error| format!("# Could not be written as YAML: {error}\n"))
}

/// Puts back what [`manifest`] left out, so that saving changes only what was edited.
pub fn restore_hidden(edited: &mut Value, live: &Value) -> Result<(), String> {
    for (pointer, name) in [
        ("/apiVersion", "apiVersion"),
        ("/kind", "kind"),
        ("/metadata/name", "metadata.name"),
        ("/metadata/namespace", "metadata.namespace"),
    ] {
        if edited.pointer(pointer).filter(|value| !value.is_null()) != live.pointer(pointer) {
            return Err(format!("{name} can't be changed on an existing object"));
        }
    }
    let Some(fields) = edited.as_object_mut() else {
        return Err("The manifest must be a set of fields".into());
    };
    match live.get("status") {
        Some(status) => fields.insert("status".into(), status.clone()),
        None => fields.remove("status"),
    };
    let Some(metadata) = fields.get_mut("metadata").and_then(Value::as_object_mut) else {
        return Err("The manifest has no metadata".into());
    };
    for field in MANAGED {
        match live["metadata"].get(field) {
            Some(value) => metadata.insert(field.into(), value.clone()),
            None => metadata.remove(field),
        };
    }
    if let Some(applied) = live["metadata"]["annotations"].get(LAST_APPLIED) {
        let annotations = metadata
            .entry("annotations")
            .or_insert_with(|| Value::Object(Map::new()));
        if annotations.is_null() {
            *annotations = Value::Object(Map::new());
        }
        if let Some(annotations) = annotations.as_object_mut() {
            annotations.insert(LAST_APPLIED.into(), applied.clone());
        }
    }
    Ok(())
}

/// The kinds that come with Kubernetes itself. Everything else is somebody's extension.
pub fn is_custom(group: &str) -> bool {
    const PREFIXES: [&str; 18] = [
        "admissionregistration",
        "apiextensions",
        "apiregistration",
        "authentication",
        "authorization",
        "certificates",
        "coordination",
        "discovery",
        "events",
        "flowcontrol.apiserver",
        "internal.apiserver",
        "metrics",
        "networking",
        "node",
        "rbac.authorization",
        "resource",
        "scheduling",
        "storage",
    ];
    match group.strip_suffix(".k8s.io") {
        Some(prefix) => !PREFIXES.contains(&prefix),
        None => !matches!(
            group,
            "" | "apps" | "autoscaling" | "batch" | "extensions" | "policy"
        ),
    }
}

pub fn kind(id: KindId, name: &str, namespaced: bool) -> Kind {
    Kind {
        custom: is_custom(&id.group),
        id,
        name: Arc::from(name),
        namespaced,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn projector(group: &str, plural: &str, name: &str) -> Projector {
        Projector {
            context: "test".into(),
            kind: kind(KindId::new(group, "v1", plural), name, true),
            printer: Vec::new(),
        }
    }

    fn deployment() -> Value {
        json!({
            "apiVersion": "apps/v1", "kind": "Deployment",
            "metadata": {
                "name": "web", "namespace": "shop", "uid": "u1", "resourceVersion": "7", "generation": 2,
                "creationTimestamp": "2026-01-01T00:00:00Z", "managedFields": [{"manager": "x"}],
                "annotations": {LAST_APPLIED: "{}"}
            },
            "spec": {
                "replicas": 3,
                "selector": {"matchLabels": {"app": "web"}, "matchExpressions": [{"key": "tier", "operator": "In", "values": ["a", "b"]}]},
                "template": {"spec": {"containers": [{
                    "name": "web", "image": "web:1", "ports": [{"containerPort": 80}],
                    "resources": {"requests": {"cpu": "250m", "memory": "128Mi"}, "limits": {"cpu": 1}}
                }]}}
            },
            "status": {"observedGeneration": 2, "readyReplicas": 3, "updatedReplicas": 3}
        })
    }

    #[test]
    fn projects_a_deployment() {
        let detail = projector("apps", "deployments", "Deployment").detail(&deployment(), &[]);
        assert_eq!(detail.row.status, Status::new(Tone::Good, "OK"));
        assert_eq!(detail.row.pods, Some((3, 3)));
        assert_eq!(detail.row.cells, ["web:1"]);
        assert_eq!(
            detail.pod_selector.as_deref(),
            Some("app=web,tier in (a,b)")
        );
        let container = &detail.containers[0];
        assert_eq!(container.cpu_request, Some(0.25));
        assert_eq!(container.cpu_limit, Some(1.));
        assert_eq!(container.memory_request, Some(134_217_728.));
        assert_eq!(container.ports, ["80/TCP"]);
        for hidden in [
            "managedFields",
            "uid",
            "last-applied",
            "status",
            "annotations",
        ] {
            assert!(
                !detail.manifest.contains(hidden),
                "{hidden} in\n{}",
                detail.manifest
            );
        }
    }

    #[test]
    fn saving_keeps_what_the_editor_does_not_show() {
        let live = deployment();
        let detail = projector("apps", "deployments", "Deployment").detail(&live, &[]);
        let mut edited: Value = serde_yaml::from_str(&detail.manifest).unwrap();
        restore_hidden(&mut edited, &live).unwrap();
        assert_eq!(edited, live, "saving without an edit must change nothing");

        edited["metadata"]["name"] = "other".into();
        assert!(restore_hidden(&mut edited, &live).is_err());
    }

    #[test]
    fn explains_why_a_pod_is_not_running() {
        let status = |status: Value| {
            super::status(&KindId::new("", "v1", "pods"), &json!({"status": status}))
        };
        assert_eq!(
            status(json!({"phase": "Running", "containerStatuses": [
                {"ready": true, "state": {"running": {}}},
                {"ready": false, "state": {"waiting": {"reason": "CrashLoopBackOff"}}}
            ]})),
            Status::new(Tone::Error, "CrashLoopBackOff")
        );
        assert_eq!(
            status(
                json!({"phase": "Pending", "conditions": [{"type": "PodScheduled", "status": "False"}]})
            ),
            Status::new(Tone::Error, "Can't be scheduled")
        );
        assert_eq!(
            status(
                json!({"phase": "Pending", "initContainerStatuses": [{"state": {"waiting": {"reason": "ErrImagePull"}}}]})
            ),
            Status::new(Tone::Error, "Init: ErrImagePull")
        );
        assert_eq!(
            status(json!({"phase": "Succeeded"})),
            Status::new(Tone::Neutral, "Completed")
        );
    }

    #[test]
    fn reads_quantities() {
        assert_eq!(quantity("250m"), Some(0.25));
        assert_eq!(quantity("1.5Gi"), Some(1_610_612_736.));
        assert_eq!(quantity("2e3"), Some(2000.));
        assert_eq!(quantity("2E"), Some(2e18));
        assert_eq!(quantity("12345678n"), Some(0.012345678));
        assert_eq!(quantity("lots"), None);
    }

    #[test]
    fn tells_extensions_from_the_built_in_kinds() {
        assert!(!is_custom("") && !is_custom("apps") && !is_custom("networking.k8s.io"));
        assert!(is_custom("cert-manager.io") && is_custom("gateway.networking.k8s.io"));
    }
}
