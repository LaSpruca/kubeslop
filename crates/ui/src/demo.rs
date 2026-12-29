//! A backend with made-up clusters. Tests run against it, and `--demo` lets anyone try the
//! interface without a cluster. Timers come from GPUI so that it also works in the browser and
//! under a test's clock.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use futures::{
    FutureExt as _, SinkExt as _, StreamExt as _, channel::mpsc, future::BoxFuture, stream,
};
use gpui::BackgroundExecutor;
use serde_json::{Value, json};
use services_api::*;

use crate::time::now;

const TICK: Duration = Duration::from_millis(1500);

/// Settings that group the made-up contexts and connect to some of them at startup, as in the
/// screenshots.
pub const SETTINGS: &str = include_str!("demo_settings.json");

pub struct DemoServices {
    executor: BackgroundExecutor,
    state: Arc<Mutex<State>>,
    /// Whether objects change by themselves.
    lively: bool,
}

#[derive(Default)]
struct State {
    rows: HashMap<Arc<str>, Object>,
    revision: u64,
    shells: HashMap<String, mpsc::UnboundedSender<Vec<u8>>>,
    /// Pretended: nothing listens on these ports.
    forwards: Vec<PortForward>,
    forwards_revision: u64,
    /// What was done to the pretend Helm releases, by context, namespace and name.
    helm: HashMap<(ContextId, String, String), HelmChanges>,
    helm_revision: u64,
    /// Pretended: installing changes only what the store page says.
    installed: HashMap<String, String>,
}

#[derive(Default)]
struct HelmChanges {
    /// The revisions rolled back to, in order.
    rollbacks: Vec<u32>,
    uninstalled: bool,
}

#[derive(Clone)]
struct Object {
    row: Row,
    changed: u64,
    /// Set by an edit; otherwise the manifest is generated from the row.
    manifest: Option<String>,
    suspended: bool,
}

struct DemoKind {
    group: &'static str,
    version: &'static str,
    plural: &'static str,
    name: &'static str,
    namespaced: bool,
    columns: &'static [&'static str],
}

const fn kind(
    group: &'static str,
    version: &'static str,
    plural: &'static str,
    name: &'static str,
    namespaced: bool,
    columns: &'static [&'static str],
) -> DemoKind {
    DemoKind {
        group,
        version,
        plural,
        name,
        namespaced,
        columns,
    }
}

const KINDS: &[DemoKind] = &[
    kind(
        "",
        "v1",
        "nodes",
        "Node",
        false,
        &["Roles", "Version", "Internal IP"],
    ),
    kind("", "v1", "namespaces", "Namespace", false, &[]),
    kind(
        "",
        "v1",
        "events",
        "Event",
        true,
        &["Reason", "Object", "Message", "Count"],
    ),
    kind("", "v1", "pods", "Pod", true, &["Restarts", "Node", "IP"]),
    kind("apps", "v1", "deployments", "Deployment", true, &["Images"]),
    kind(
        "apps",
        "v1",
        "statefulsets",
        "StatefulSet",
        true,
        &["Images"],
    ),
    kind("apps", "v1", "daemonsets", "DaemonSet", true, &["Images"]),
    kind(
        "apps",
        "v1",
        "replicasets",
        "ReplicaSet",
        true,
        &["Revision", "Images"],
    ),
    kind("batch", "v1", "jobs", "Job", true, &["Images"]),
    kind(
        "batch",
        "v1",
        "cronjobs",
        "CronJob",
        true,
        &["Schedule", "Last run"],
    ),
    kind(
        "",
        "v1",
        "services",
        "Service",
        true,
        &["Type", "Cluster IP", "Ports"],
    ),
    kind(
        "networking.k8s.io",
        "v1",
        "ingresses",
        "Ingress",
        true,
        &["Class", "Hosts"],
    ),
    kind("", "v1", "configmaps", "ConfigMap", true, &["Keys"]),
    kind("", "v1", "secrets", "Secret", true, &["Type", "Keys"]),
    kind(
        "helm.sh",
        "v3",
        "releases",
        "HelmRelease",
        true,
        &["Chart", "Version", "App version", "Revision"],
    ),
    kind(
        "",
        "v1",
        "persistentvolumeclaims",
        "PersistentVolumeClaim",
        true,
        &["Capacity", "Storage class"],
    ),
    kind("", "v1", "serviceaccounts", "ServiceAccount", true, &[]),
    kind(
        "cert-manager.io",
        "v1",
        "certificates",
        "Certificate",
        true,
        &["Secret", "Issuer"],
    ),
    kind("cert-manager.io", "v1", "issuers", "Issuer", true, &[]),
    kind(
        "argoproj.io",
        "v1alpha1",
        "applications",
        "Application",
        true,
        &["Sync status", "Health"],
    ),
    kind(
        "monitoring.coreos.com",
        "v1",
        "servicemonitors",
        "ServiceMonitor",
        true,
        &[],
    ),
    kind(
        "shop.example.com",
        "v1",
        "storefronts",
        "Storefront",
        true,
        &["Theme", "Replicas"],
    ),
];

const CONTEXTS: &[(&str, &str, &str, u32)] = &[
    (
        "gke-prod-us-east1",
        "~/.kube/config",
        "v1.33.4-gke.1200",
        24,
    ),
    (
        "gke-prod-europe-west4",
        "~/.kube/config",
        "v1.33.4-gke.1200",
        18,
    ),
    ("gke-staging", "~/.kube/config", "v1.34.1-gke.2000", 6),
    ("kind-local", "~/.kube/config", "v1.34.0", 1),
    ("homelab-k3s", "~/.kube/homelab.yaml", "v1.32.6+k3s1", 3),
    ("office-lab", "~/.kube/homelab.yaml", "", 0),
];

/// Release, namespace, chart, chart version, app version, revision, status, and what it made.
type DemoRelease = (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    u32,
    &'static str,
    &'static [(&'static str, &'static str, &'static str)],
);

const RELEASES: &[DemoRelease] = &[
    (
        "prometheus",
        "monitoring",
        "kube-prometheus-stack",
        "79.1.0",
        "v0.86.1",
        14,
        "deployed",
        &[
            ("apps", "statefulsets", "prometheus"),
            ("apps", "daemonsets", "node-exporter"),
        ],
    ),
    (
        "grafana",
        "monitoring",
        "grafana",
        "10.1.4",
        "12.2.1",
        6,
        "deployed",
        &[("apps", "deployments", "grafana")],
    ),
    (
        "cert-manager",
        "cert-manager",
        "cert-manager",
        "v1.19.1",
        "v1.19.1",
        3,
        "deployed",
        &[("apps", "deployments", "cert-manager")],
    ),
    (
        "redis",
        "data",
        "redis",
        "23.2.1",
        "8.2.2",
        2,
        "failed",
        &[("apps", "statefulsets", "redis")],
    ),
];

fn release_status(status: &str) -> Status {
    match status {
        "deployed" => Status::new(Tone::Good, "Deployed"),
        "failed" => Status::new(Tone::Error, "Failed"),
        _ => Status::new(Tone::Neutral, "Superseded"),
    }
}

fn release_rows(context: &ContextId, state: &State) -> Vec<Arc<Row>> {
    let seed = i64::from(hash(&context.0) % 50);
    let mut rows = Vec::new();
    for (index, (name, namespace, chart, version, app, revision, status, _)) in
        RELEASES.iter().enumerate()
    {
        let key = (context.clone(), namespace.to_string(), name.to_string());
        let changes = state.helm.get(&key);
        if changes.is_some_and(|changes| changes.uninstalled) {
            continue;
        }
        let rolled = changes.map_or(0, |changes| changes.rollbacks.len() as u32);
        let (revision, status, created) = match rolled {
            0 => (
                *revision,
                *status,
                now() - 3600 * (5 + 31 * index as i64 + seed),
            ),
            _ => (revision + rolled, "deployed", now()),
        };
        rows.push(Arc::new(Row {
            uid: format!("helm:{namespace}/{name}").into(),
            object: ObjectRef {
                context: context.clone(),
                kind: KindId::helm_release(),
                kind_name: "HelmRelease".into(),
                namespace: (*namespace).into(),
                name: (*name).into(),
            },
            status: release_status(status),
            created,
            pods: None,
            system: false,
            cells: vec![
                (*chart).into(),
                (*version).into(),
                (*app).into(),
                revision.to_string(),
            ],
        }));
    }
    rows
}

fn release_detail(object: &ObjectRef, state: &State) -> Result<Response, ServiceError> {
    let key = (
        object.context.clone(),
        object.namespace.to_string(),
        object.name.to_string(),
    );
    let changes = state.helm.get(&key);
    let found = RELEASES
        .iter()
        .find(|release| release.0 == &*object.name && release.1 == &*object.namespace)
        .filter(|_| !changes.is_some_and(|changes| changes.uninstalled));
    let Some((name, namespace, chart, version, app, revision, status, made)) = found else {
        return Err(ServiceError::new(
            ErrorKind::NotFound,
            "This release no longer exists.",
        ));
    };
    let updated = now() - 3600 * 5;
    let resources = made
        .iter()
        .filter_map(|(group, plural, made)| {
            let kind = KINDS
                .iter()
                .find(|kind| kind.group == *group && kind.plural == *plural)?;
            Some(ObjectRef {
                context: object.context.clone(),
                kind: kind.id(),
                kind_name: kind.name.into(),
                namespace: (*namespace).into(),
                name: (*made).into(),
            })
        })
        .collect();
    let manifest = made
        .iter()
        .map(|(group, plural, made)| {
            let kind = KINDS
                .iter()
                .find(|kind| kind.group == *group && kind.plural == *plural)
                .map_or("Deployment", |kind| kind.name);
            format!(
                "---\n# Source: {chart}/templates/{plural}.yaml\napiVersion: {group}/v1\nkind: {kind}\nmetadata:\n  name: {made}\n  namespace: {namespace}\n  labels:\n    app.kubernetes.io/instance: {name}\n    app.kubernetes.io/managed-by: Helm\n"
            )
        })
        .collect();
    let history = (revision.saturating_sub(9).max(1)..=*revision)
        .rev()
        .map(|number| {
            let latest = number == *revision;
            let (status, description) = match (latest, *status) {
                (true, "failed") => (
                    "failed",
                    "Upgrade \"redis\" failed: timed out waiting for the condition",
                ),
                (true, _) => ("deployed", "Upgrade complete"),
                (false, "failed") if number + 1 == *revision => ("deployed", "Upgrade complete"),
                _ => (
                    "superseded",
                    if number == 1 {
                        "Install complete"
                    } else {
                        "Upgrade complete"
                    },
                ),
            };
            HelmRevision {
                revision: number,
                status: release_status(status),
                chart: format!("{chart}-{version}"),
                app_version: (*app).into(),
                updated: Some(updated - i64::from(revision - number) * 86_400 * 3),
                description: description.into(),
            }
        })
        .collect::<Vec<_>>();
    let mut history = history;
    let rollbacks = changes.map_or(&[][..], |changes| changes.rollbacks.as_slice());
    for (index, to) in rollbacks.iter().enumerate() {
        for earlier in &mut history {
            earlier.status = release_status("superseded");
        }
        history.insert(
            0,
            HelmRevision {
                revision: revision + index as u32 + 1,
                status: release_status("deployed"),
                chart: format!("{chart}-{version}"),
                app_version: (*app).into(),
                updated: Some(now()),
                description: format!("Rollback to {to}"),
            },
        );
    }
    let revision = &history[0].revision;
    let status = if rollbacks.is_empty() {
        *status
    } else {
        "deployed"
    };
    Ok(Response::HelmRelease(Box::new(HelmRelease {
        revision: *revision,
        status: release_status(status),
        chart: (*chart).into(),
        chart_version: (*version).into(),
        app_version: (*app).into(),
        description: history[0].description.clone(),
        first_deployed: Some(updated - i64::from(*revision) * 86_400 * 3),
        last_deployed: history[0].updated,
        notes: format!(
            "{chart} has been installed in {namespace}.\n\nCheck its pods with:\n  kubectl --namespace {namespace} get pods -l app.kubernetes.io/instance={name}\n"
        ),
        values: "replicaCount: 2\nresources:\n  requests:\n    cpu: 250m\n    memory: 256Mi\n"
            .to_string(),
        all_values: format!(
            "image:\n  pullPolicy: IfNotPresent\n  tag: {app}\nreplicaCount: 2\nresources:\n  requests:\n    cpu: 250m\n    memory: 256Mi\nservice:\n  port: 80\n  type: ClusterIP\n"
        ),
        manifest,
        resources,
        history,
    })))
}

/// Name, plural, namespace, pods wanted.
const APPS: &[(&str, &str, &str, u32)] = &[
    ("checkout", "deployments", "shop", 6),
    ("storefront", "deployments", "shop", 8),
    ("cart", "deployments", "shop", 4),
    ("search", "deployments", "shop", 3),
    ("recommendations", "deployments", "shop", 2),
    ("payments-api", "deployments", "payments", 5),
    ("payments-worker", "deployments", "payments", 3),
    ("ledger", "statefulsets", "payments", 3),
    ("fraud-check", "deployments", "payments", 2),
    ("postgres", "statefulsets", "data", 3),
    ("redis", "statefulsets", "data", 3),
    ("kafka", "statefulsets", "data", 3),
    ("nightly-report", "cronjobs", "data", 0),
    ("db-backup", "cronjobs", "data", 0),
    ("migrate-schema", "jobs", "data", 1),
    ("grafana", "deployments", "monitoring", 1),
    ("prometheus", "statefulsets", "monitoring", 2),
    ("node-exporter", "daemonsets", "monitoring", 4),
    ("coredns", "deployments", "kube-system", 2),
    ("metrics-server", "deployments", "kube-system", 1),
    ("kube-proxy", "daemonsets", "kube-system", 4),
    ("cert-manager", "deployments", "cert-manager", 1),
];

fn hash(text: &str) -> u32 {
    text.bytes().fold(2_166_136_261, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(16_777_619)
    })
}

fn suffix(text: &str, length: usize) -> String {
    const LETTERS: &[u8] = b"bcdfghjklmnpqrstvwxz2456789";
    let mut value = u64::from(hash(text)) << 20 | u64::from(hash(&format!("{text}."))) >> 12;
    (0..length)
        .map(|_| {
            let letter = LETTERS[(value % LETTERS.len() as u64) as usize];
            value /= LETTERS.len() as u64;
            letter as char
        })
        .collect()
}

impl DemoKind {
    fn id(&self) -> KindId {
        KindId::new(self.group, self.version, self.plural)
    }
}

fn demo_kind(plural: &str) -> &'static DemoKind {
    KINDS
        .iter()
        .find(|kind| kind.plural == plural)
        .unwrap_or(&KINDS[0])
}

impl State {
    fn add(
        &mut self,
        context: &ContextId,
        plural: &str,
        namespace: &str,
        name: &str,
        status: Status,
        cells: Vec<String>,
    ) -> Arc<str> {
        let kind = demo_kind(plural);
        let key = format!("{context}/{plural}/{namespace}/{name}");
        let uid: Arc<str> = key.as_str().into();
        self.revision += 1;
        let row = Row {
            uid: uid.clone(),
            object: ObjectRef {
                context: context.clone(),
                kind: kind.id(),
                kind_name: kind.name.into(),
                namespace: namespace.into(),
                name: name.into(),
            },
            status,
            created: now() - 3600 - i64::from(hash(&key) % 4_000_000),
            pods: None,
            system: namespace == "kube-system" || name.starts_with("kube-"),
            cells,
        };
        let object = Object {
            row,
            changed: self.revision,
            manifest: None,
            suspended: false,
        };
        self.rows.insert(uid.clone(), object);
        uid
    }

    fn seed(&mut self) {
        let good = |text| Status::new(Tone::Good, text);
        let plain = |text| Status::new(Tone::Neutral, text);
        for (context, _, version, nodes) in CONTEXTS {
            let context = &ContextId::from(*context);
            for index in 0..*nodes {
                let name = format!("{context}-pool-{}", suffix(&format!("{context}{index}"), 5));
                let cells = vec![
                    "worker".into(),
                    version.to_string(),
                    format!("10.128.0.{}", index + 2),
                ];
                self.add(context, "nodes", "", &name, good("Ready"), cells);
            }
            let mut namespaces: Vec<_> = APPS.iter().map(|app| app.2).collect();
            namespaces.extend(["default"]);
            namespaces.sort_unstable();
            namespaces.dedup();
            for namespace in namespaces {
                self.add(context, "namespaces", "", namespace, good("Active"), vec![]);
                self.add(
                    context,
                    "serviceaccounts",
                    namespace,
                    "default",
                    plain(""),
                    vec![],
                );
                let cells = vec!["ca.crt".into()];
                self.add(
                    context,
                    "configmaps",
                    namespace,
                    "kube-root-ca.crt",
                    plain(""),
                    cells,
                );
            }
            for (name, plural, namespace, wanted) in APPS {
                // Small clusters don't run everything.
                if *nodes < 4 && hash(&format!("{context}{name}")).is_multiple_of(3) {
                    continue;
                }
                self.add_app(context, name, plural, namespace, *wanted);
            }
            let cells = vec!["shop-example-com-tls".into(), "letsencrypt".into()];
            self.add(
                context,
                "certificates",
                "shop",
                "shop-example-com",
                good("Ready"),
                cells,
            );
            self.add(
                context,
                "issuers",
                "cert-manager",
                "letsencrypt",
                good("Ready"),
                vec![],
            );
            let cells = vec!["Synced".into(), "Healthy".into()];
            self.add(context, "applications", "argocd", "shop", plain(""), cells);
            self.add(
                context,
                "servicemonitors",
                "monitoring",
                "checkout",
                plain(""),
                vec![],
            );
            let cells = vec!["midnight".into(), "8".into()];
            self.add(context, "storefronts", "shop", "main", plain(""), cells);
        }
        self.break_something();
    }

    fn add_app(
        &mut self,
        context: &ContextId,
        name: &str,
        plural: &str,
        namespace: &str,
        wanted: u32,
    ) {
        let good = |text| Status::new(Tone::Good, text);
        let plain = |text| Status::new(Tone::Neutral, text);
        let image = format!("registry.example.com/{name}:1.{}.2", hash(name) % 40);
        let (status, cells) = match plural {
            "cronjobs" => (
                plain("Scheduled"),
                vec!["0 2 * * *".into(), "9h ago".into()],
            ),
            "jobs" => (good("Complete"), vec![image.clone()]),
            _ => (good("OK"), vec![image.clone()]),
        };
        let uid = self.add(context, plural, namespace, name, status, cells);
        if plural == "cronjobs" {
            return;
        }
        if let Some(object) = self.rows.get_mut(&uid) {
            object.row.pods = Some((wanted, wanted));
        }
        let mut owner = name.to_string();
        if plural == "deployments" {
            owner = format!("{name}-{}", suffix(&format!("{context}{name}"), 9));
            let revision = (hash(name) % 20 + 3).to_string();
            let set = self.add(
                context,
                "replicasets",
                namespace,
                &owner,
                good("OK"),
                vec![revision, image],
            );
            if let Some(object) = self.rows.get_mut(&set) {
                object.row.pods = Some((wanted, wanted));
            }
        }
        for index in 0..wanted {
            let pod = if plural == "statefulsets" {
                format!("{name}-{index}")
            } else {
                format!("{owner}-{}", suffix(&format!("{uid}{index}"), 5))
            };
            self.add_pod(context, namespace, &pod);
        }
        let port = if name == "postgres" {
            "5432/TCP"
        } else {
            "80/TCP"
        };
        let address = format!("10.96.{}.{}", hash(name) % 250, hash(&uid) % 250);
        let cells = vec!["ClusterIP".into(), address, port.into()];
        self.add(context, "services", namespace, name, plain(""), cells);
        let cells = vec![
            "application.yaml, features.json, nginx.conf, entrypoint.sh, .htaccess, config.php"
                .into(),
        ];
        self.add(
            context,
            "configmaps",
            namespace,
            &format!("{name}-config"),
            plain(""),
            cells,
        );
        if plural == "statefulsets" {
            let cells = vec!["Opaque".into(), "password, username, settings.toml".into()];
            self.add(
                context,
                "secrets",
                namespace,
                &format!("{name}-credentials"),
                plain(""),
                cells,
            );
            let cells = vec!["50Gi".into(), "standard-rwo".into()];
            let claim = format!("data-{name}-0");
            self.add(
                context,
                "persistentvolumeclaims",
                namespace,
                &claim,
                good("Bound"),
                cells,
            );
        }
        if name == "storefront" {
            let cells = vec!["nginx".into(), "shop.example.com".into()];
            self.add(context, "ingresses", namespace, name, plain(""), cells);
        }
    }

    fn add_pod(&mut self, context: &ContextId, namespace: &str, name: &str) -> Arc<str> {
        let node = format!(
            "{context}-pool-{}",
            suffix(&format!("{context}{}", hash(name) % 3), 5)
        );
        let address = format!("10.4.{}.{}", hash(name) % 200, hash(node.as_str()) % 250);
        let cells = vec!["0".into(), node, address];
        self.add(
            context,
            "pods",
            namespace,
            name,
            Status::new(Tone::Good, "Running"),
            cells,
        )
    }

    /// One failing and one updating workload, so the interface has something to say.
    fn break_something(&mut self) {
        let failing = "gke-prod-us-east1/deployments/payments/fraud-check";
        let updating = "gke-staging/deployments/shop/search";
        let mut pods = Vec::new();
        for (key, tone, text, pods_ready) in [
            (failing, Tone::Error, "CrashLoopBackOff", (0, 2)),
            (updating, Tone::Warning, "Updating", (2, 3)),
        ] {
            if let Some(object) = self.rows.get_mut(key) {
                object.row.status = Status::new(tone, text);
                object.row.pods = Some(pods_ready);
                let row = &object.row;
                pods.push((row.object.clone(), tone, text));
            }
        }
        for (owner, tone, text) in pods {
            let mut broken = self
                .rows
                .values_mut()
                .filter(|object| runs(&owner, &object.row))
                .collect::<Vec<_>>();
            broken.sort_by(|a, b| a.row.uid.cmp(&b.row.uid));
            let count = if tone == Tone::Error { broken.len() } else { 1 };
            for pod in broken.into_iter().take(count) {
                let text = if tone == Tone::Error {
                    text
                } else {
                    "ContainerCreating"
                };
                pod.row.status = Status::new(tone, text);
                if tone == Tone::Error {
                    pod.row.cells[0] = "14".into();
                }
            }
            self.event(
                &owner,
                "Warning",
                "BackOff",
                "Back-off restarting failed container",
            );
        }
        let context = ContextId::from("gke-prod-us-east1");
        let checkout = self
            .rows
            .get(format!("{context}/deployments/shop/checkout").as_str());
        if let Some(owner) = checkout.map(|object| object.row.object.clone()) {
            self.event(
                &owner,
                "Normal",
                "ScalingReplicaSet",
                "Scaled up replica set to 6",
            );
        }
    }

    fn event(&mut self, about: &ObjectRef, class: &str, reason: &str, message: &str) {
        let name = format!(
            "{}.{}",
            about.name,
            suffix(&format!("{}{reason}", self.revision), 8)
        );
        let tone = if class == "Warning" {
            Tone::Warning
        } else {
            Tone::Neutral
        };
        let object = format!("{}/{}", about.kind_name, about.name);
        let cells = vec![reason.into(), object, message.into(), "1".into()];
        let uid = self.add(
            &about.context,
            "events",
            &about.namespace,
            &name,
            Status::new(tone, class),
            cells,
        );
        if let Some(event) = self.rows.get_mut(&uid) {
            event.row.created = now();
        }
    }

    /// Adds an object as the API server would: checked, named by its manifest, and with
    /// `stringData` moved into `data`. A dry run leaves nothing behind.
    fn create(
        &mut self,
        context: ContextId,
        kind: &KindId,
        manifest: &str,
        dry_run: bool,
    ) -> Result<Response, ServiceError> {
        let invalid = |message: String| ServiceError::new(ErrorKind::Invalid, message);
        let mut value: Value =
            serde_yaml::from_str(manifest).map_err(|error| invalid(error.to_string()))?;
        let demo = KINDS
            .iter()
            .find(|demo| demo.group == &*kind.group && demo.plural == &*kind.plural)
            .ok_or_else(|| invalid(format!("{kind} isn't served here")))?;
        if let Some(written) = value["kind"].as_str()
            && written != demo.name
        {
            let message = format!(
                "This creates a {}, but the manifest is for a {written}",
                demo.name
            );
            return Err(invalid(message));
        }
        let text = |pointer: &str| {
            value
                .pointer(pointer)
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .map(str::to_string)
        };
        let name =
            text("/metadata/name").ok_or_else(|| invalid("The manifest needs a name".into()))?;
        let namespace = match demo.namespaced {
            true => text("/metadata/namespace")
                .ok_or_else(|| invalid(format!("Say which namespace the {} goes in", demo.name)))?,
            false => String::new(),
        };
        let object = ObjectRef {
            context: context.clone(),
            kind: demo.id(),
            kind_name: demo.name.into(),
            namespace: namespace.as_str().into(),
            name: name.as_str().into(),
        };
        if self.rows.contains_key(key(&object).as_str()) {
            let message = format!("{} \"{name}\" already exists", demo.name);
            return Err(ServiceError::new(ErrorKind::Conflict, message));
        }
        if let Some(Value::Object(plain)) =
            value.as_object_mut().and_then(|v| v.remove("stringData"))
        {
            use base64::Engine as _;
            let data = value["data"].as_object().cloned().unwrap_or_default();
            let mut data = data;
            for (field, text) in plain {
                let encoded = base64::engine::general_purpose::STANDARD
                    .encode(text.as_str().unwrap_or_default());
                data.insert(field, encoded.into());
            }
            value["data"] = Value::Object(data);
        }
        let keys = || {
            let data = value["data"].as_object().into_iter().flatten();
            data.map(|(field, _)| field.clone())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let cells = match demo.plural {
            "configmaps" => vec![keys()],
            "secrets" => vec![
                value["type"].as_str().unwrap_or("Opaque").to_string(),
                keys(),
            ],
            _ => vec![String::new(); demo.columns.len()],
        };
        let status = Status::new(Tone::Neutral, "");
        let uid = self.add(&context, demo.plural, &namespace, &name, status, cells);
        let manifest = serde_yaml::to_string(&value).map_err(|error| invalid(error.to_string()))?;
        self.touch(&uid, |object| object.manifest = Some(manifest));
        let detail = self.detail(&object);
        if dry_run {
            self.rows.remove(&uid);
            self.revision += 1;
        }
        Ok(Response::Applied(Box::new(detail?)))
    }

    /// Forwards as the real backend would, picking a pod and its port, without listening.
    fn start_forward(&mut self, spec: PortForwardSpec) -> Result<Response, ServiceError> {
        let invalid = |message: String| ServiceError::new(ErrorKind::Invalid, message);
        let target = &spec.target;
        self.detail(target)?;
        let (pod, pod_port) = if target.kind.is("", "pods") {
            (target.name.to_string(), spec.port)
        } else {
            let pod = self
                .pods_of(target)
                .into_iter()
                .find(|pod| pod.status.tone == Tone::Good)
                .ok_or_else(|| invalid(format!("No pod of {} is running", target.name)))?;
            // Demo Services send port 80 to the containers' 8080.
            let port = match (target.kind.is("", "services"), spec.port) {
                (true, 80) => 8080,
                (true, other) if other != 5432 => {
                    return Err(invalid(format!("{} has no port {other}", target.name)));
                }
                (_, port) => port,
            };
            (pod.object.name.to_string(), port)
        };
        let taken = |port: u16| {
            self.forwards
                .iter()
                .any(|forward| forward.local_port == port)
        };
        let local_port = match spec.local_port {
            Some(port) if taken(port) => {
                return Err(invalid(format!(
                    "Port {port} on this computer can't be used: it is in use"
                )));
            }
            Some(port) => port,
            None => (40_000..)
                .map(|port| port + (hash(&target.name) % 9_000) as u16)
                .find(|port| !taken(*port))
                .unwrap_or(40_000),
        };
        self.forwards_revision += 1;
        let forward = PortForward {
            id: format!("forward-{}", self.forwards_revision),
            spec,
            local_port,
            pod,
            pod_port,
            connections: 0,
            error: None,
        };
        self.forwards.push(forward.clone());
        Ok(Response::PortForward(forward))
    }

    /// Starts a Job as the real backend would, named the way the API server would name it, with
    /// a pod that is already running.
    fn trigger(&mut self, cronjob: &ObjectRef) -> Result<Response, ServiceError> {
        self.detail(cronjob)?;
        let seed = format!("{}{}", key(cronjob), self.revision);
        let name = format!("{}-manual-{}", cronjob.name, suffix(&seed, 5));
        let (context, namespace) = (&cronjob.context, &*cronjob.namespace);
        let app = app_of(cronjob);
        let image = format!("registry.example.com/{app}:1.{}.2", hash(&app) % 40);
        let running = Status::new(Tone::Good, "Running");
        let job = self.add(context, "jobs", namespace, &name, running, vec![image]);
        self.touch(&job, |job| {
            job.row.created = now();
            job.row.pods = Some((1, 1));
        });
        let pod = self.add_pod(context, namespace, &format!("{name}-{}", suffix(&name, 5)));
        self.touch(&pod, |pod| pod.row.created = now());
        let message = format!("Created job {name}");
        self.event(cronjob, "Normal", "SuccessfulCreate", &message);
        let job = self.rows[&job].row.object.clone();
        Ok(Response::Applied(Box::new(self.detail(&job)?)))
    }

    /// Cordons the node and moves its pods to the others, except DaemonSets' pods, which stay.
    /// With nowhere to go, the replacements wait.
    fn drain(&mut self, node: &ObjectRef) -> Result<Response, ServiceError> {
        self.detail(node)?;
        self.touch(&key(node), |object| object.suspended = true);
        let context = &node.context;
        let in_context = |object: &&Object| object.row.object.context == *context;
        let mut others: Vec<_> = self
            .rows
            .values()
            .filter(in_context)
            .filter(|object| object.row.object.kind.is("", "nodes") && !object.suspended)
            .map(|object| object.row.object.name.to_string())
            .collect();
        others.sort_unstable();
        let daemons: Vec<_> = self
            .rows
            .values()
            .filter(in_context)
            .filter(|object| object.row.object.kind.is("apps", "daemonsets"))
            .map(|object| object.row.object.clone())
            .collect();
        let mut leaving: Vec<_> = self
            .rows
            .values()
            .filter(in_context)
            .map(|object| &object.row)
            .filter(|row| {
                row.object.kind.is("", "pods")
                    && row.cells.get(1).is_some_and(|cell| *cell == *node.name)
                    && !daemons.iter().any(|daemon| runs(daemon, row))
            })
            .map(|row| row.object.clone())
            .collect();
        leaving.sort_by(|a, b| a.name.cmp(&b.name));
        for (index, pod) in leaving.iter().enumerate() {
            self.rows.remove(key(pod).as_str());
            // A StatefulSet's pod comes back under its own name; the rest get a new one.
            let name = match pod.name.rsplit_once('-') {
                Some((owner, last)) if last.len() == 5 => {
                    format!(
                        "{owner}-{}",
                        suffix(&format!("{}{}", pod.name, self.revision), 5)
                    )
                }
                _ => pod.name.to_string(),
            };
            let replacement = self.add_pod(context, &pod.namespace, &name);
            let target = others.get(index % others.len().max(1)).cloned();
            self.touch(&replacement, |pod| {
                pod.row.created = now();
                match target {
                    Some(node) => pod.row.cells[1] = node,
                    None => {
                        pod.row.cells[1] = String::new();
                        pod.row.status = Status::new(Tone::Warning, "Pending");
                    }
                }
            });
        }
        let message = format!("Node {} status is now: NodeNotSchedulable", node.name);
        self.event(node, "Normal", "NodeNotSchedulable", &message);
        Ok(Response::Done)
    }

    fn touch(&mut self, uid: &str, change: impl FnOnce(&mut Object)) {
        self.revision += 1;
        if let Some(object) = self.rows.get_mut(uid) {
            change(object);
            object.changed = self.revision;
        }
    }

    fn set_pods(&mut self, object: &ObjectRef, wanted: u32) {
        let uid = key(object);
        let pods: Vec<_> = self.pods_of(object);
        if pods.len() as u32 > wanted {
            for pod in &pods[wanted as usize..] {
                self.rows.remove(&pod.uid);
            }
            self.revision += 1;
        }
        for index in pods.len() as u32..wanted {
            let name = format!(
                "{}-{}",
                object.name,
                suffix(&format!("{uid}{index}{}", self.revision), 5)
            );
            let pod = self.add_pod(&object.context, &object.namespace, &name);
            self.touch(&pod, |pod| pod.row.created = now());
        }
        self.touch(&uid, |object| object.row.pods = Some((wanted, wanted)));
        self.event(
            object,
            "Normal",
            "ScalingReplicaSet",
            &format!("Scaled to {wanted}"),
        );
    }

    fn pods_of(&self, owner: &ObjectRef) -> Vec<Row> {
        let mut pods: Vec<_> = self
            .rows
            .values()
            .filter(|object| runs(owner, &object.row))
            .map(|object| object.row.clone())
            .collect();
        pods.sort_by(|a, b| a.uid.cmp(&b.uid));
        pods
    }

    fn matches(&self, query: &ResourceQuery) -> HashMap<Arc<str>, (u64, Row)> {
        self.rows
            .values()
            .filter(|object| {
                let row = &object.row;
                row.object.context == query.context
                    && row.object.kind == query.kind
                    && query
                        .namespace
                        .as_deref()
                        .is_none_or(|ns| ns == &*row.object.namespace)
                    && query.labels.as_deref().is_none_or(|labels| {
                        let app = labels.strip_prefix("app=").unwrap_or(labels);
                        app_of(&row.object) == app
                    })
                    && query.fields.as_deref().is_none_or(|fields| {
                        fields.split(',').all(|field| match field.split_once('=') {
                            Some(("involvedObject.name", name)) => {
                                row.object.name.starts_with(name)
                            }
                            Some(("spec.nodeName", node)) => {
                                row.cells.get(1).is_some_and(|cell| cell == node)
                            }
                            _ => true,
                        })
                    })
            })
            .map(|object| (object.row.uid.clone(), (object.changed, object.row.clone())))
            .collect()
    }

    fn detail(&self, object: &ObjectRef) -> Result<ObjectDetail, ServiceError> {
        let key = key(object);
        let stored = self.rows.get(key.as_str()).ok_or_else(|| {
            let message = format!("{} \"{}\" not found", object.kind, object.name);
            ServiceError::new(ErrorKind::NotFound, message)
        })?;
        let row = stored.row.clone();
        let app = app_of(object);
        let runs_pods = object.kind.runs_pods();
        let scaled = object.kind.scalable();
        let image = format!("registry.example.com/{app}:1.{}.2", hash(&app) % 40);
        let container = Container {
            name: app.clone(),
            image,
            init: false,
            status: object.kind.is("", "pods").then(|| row.status.clone()),
            restarts: row
                .cells
                .first()
                .and_then(|cell| cell.parse().ok())
                .unwrap_or(0),
            ports: vec!["http 8080/TCP".into(), "metrics 9090/TCP".into()],
            cpu_request: Some(0.25),
            cpu_limit: Some(1.),
            memory_request: Some(268_435_456.),
            memory_limit: Some(536_870_912.),
        };
        let labels = BTreeMap::from([
            ("app".to_string(), app.clone()),
            ("app.kubernetes.io/managed-by".into(), "Helm".into()),
        ]);
        let data_keys = match &*object.kind.plural {
            "secrets" => row.cells[1].split(", ").map(Into::into).collect(),
            "configmaps" => row.cells[0].split(", ").map(Into::into).collect(),
            _ => Vec::new(),
        };
        Ok(ObjectDetail {
            manifest: stored
                .manifest
                .clone()
                .unwrap_or_else(|| manifest(&row, &app)),
            columns: columns(&object.kind.plural),
            resource_version: stored.changed.to_string(),
            labels,
            annotations: BTreeMap::new(),
            conditions: if runs_pods {
                vec![Condition {
                    name: if scaled { "Available" } else { "Ready" }.into(),
                    holds: row.status.tone == Tone::Good,
                    tone: row.status.tone,
                    reason: if scaled {
                        "MinimumReplicasAvailable"
                    } else {
                        ""
                    }
                    .into(),
                    message: String::new(),
                    since: row.created,
                }]
            } else {
                Vec::new()
            },
            containers: if runs_pods {
                vec![container]
            } else {
                Vec::new()
            },
            owners: Vec::new(),
            pod_selector: (runs_pods && !object.kind.is("", "pods")).then(|| format!("app={app}")),
            replicas: scaled.then(|| row.pods.map_or(0, |pods| pods.1)),
            suspended: object
                .kind
                .is("batch", "cronjobs")
                .then_some(stored.suspended),
            unschedulable: object.kind.is("", "nodes").then_some(stored.suspended),
            data_keys,
            facts: Vec::new(),
            row,
        })
    }
}

fn key(object: &ObjectRef) -> String {
    format!(
        "{}/{}/{}/{}",
        object.context, object.kind.plural, object.namespace, object.name
    )
}

fn runs(owner: &ObjectRef, pod: &Row) -> bool {
    pod.object.kind.is("", "pods")
        && pod.object.context == owner.context
        && pod.object.namespace == owner.namespace
        && app_of(&pod.object) == app_of(owner)
}

/// The app an object belongs to, going by its name.
fn app_of(object: &ObjectRef) -> String {
    APPS.iter()
        .map(|app| app.0)
        .filter(|app| {
            object
                .name
                .strip_prefix(app)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
        })
        .max_by_key(|app| app.len())
        .map_or_else(|| object.name.to_string(), Into::into)
}

fn columns(plural: &str) -> Vec<Column> {
    demo_kind(plural)
        .columns
        .iter()
        .map(|name| match *name {
            "Restarts" | "Count" | "Revision" | "Replicas" => Column::number(name),
            name => Column::text(name),
        })
        .collect()
}

const CONFIG_MAP_DATA: &str = r#"data:
  application.yaml: |
    server:
      port: 8080
    logging:
      level: info
  features.json: |
    {
      "newCheckout": true,
      "regions": ["eu", "us"]
    }
  nginx.conf: |
    server {
        listen 80;
        location / {
            proxy_pass http://127.0.0.1:8080;
            proxy_set_header Host $host;
        }
    }
  entrypoint.sh: |
    #!/bin/sh
    set -e
    if [ -n "$MIGRATE" ]; then
      echo "Migrating $DATABASE"
    fi
    exec /app/server "$@"
  .htaccess: |
    RewriteEngine On
    <IfModule mod_headers.c>
      Header set X-Frame-Options "DENY"
    </IfModule>
    RewriteCond %{HTTPS} off
    RewriteRule ^(.*)$ https://%{HTTP_HOST}/$1 [L,R=301]
  config.php: |
    <?php
    // Read once at start-up.
    return [
        'debug' => false,
        'cache' => ['driver' => 'redis', 'ttl' => 300],
    ];
"#;

fn manifest(row: &Row, app: &str) -> String {
    let object = &row.object;
    let mut text = format!(
        "apiVersion: {}\nkind: {}\nmetadata:\n  name: {}\n",
        object.kind.api_version(),
        object.kind_name,
        object.name
    );
    if !object.namespace.is_empty() {
        text += &format!("  namespace: {}\n", object.namespace);
    }
    text += &format!("  labels:\n    app: {app}\n    app.kubernetes.io/managed-by: Helm\n");
    let template = |indent: usize| {
        let body = format!(
            "containers:\n  - name: {app}\n    image: registry.example.com/{app}:1.{}.2\n    ports:\n      - name: http\n        containerPort: 8080\n        protocol: TCP\n      - name: metrics\n        containerPort: 9090\n        protocol: TCP\n    env:\n      - name: LOG_LEVEL\n        value: \"info\"\n    resources:\n      limits:\n        cpu: \"1\"\n        memory: 512Mi\n      requests:\n        cpu: 250m\n        memory: 256Mi\n    readinessProbe:\n      httpGet:\n        path: /healthz\n        port: http\n      periodSeconds: 10\nrestartPolicy: Always\nterminationGracePeriodSeconds: 30\n",
            hash(app) % 40
        );
        body.lines()
            .map(|line| format!("{:indent$}{line}\n", ""))
            .collect::<String>()
    };
    match &*object.kind.plural {
        "pods" => text + "spec:\n" + &template(2),
        "deployments" | "statefulsets" | "replicasets" => {
            let replicas = row.pods.map_or(0, |pods| pods.1);
            text + &format!(
                "spec:\n  replicas: {replicas}\n  revisionHistoryLimit: 10\n  selector:\n    matchLabels:\n      app: {app}\n  template:\n    metadata:\n      labels:\n        app: {app}\n    spec:\n"
            ) + &template(6)
        }
        "configmaps" if &*object.name == "kube-root-ca.crt" => {
            text + "data:\n  ca.crt: |\n    -----BEGIN CERTIFICATE-----\n    MIIDBTCCAe2gAwIBAgIIDemoOnlyMA0GCSqGSIb3DQEBCwUAMBUxEzARBgNVBAMT\n    -----END CERTIFICATE-----\n"
        }
        "configmaps" => text + CONFIG_MAP_DATA,
        // `settings.toml` reads `[database]\nurl = "postgres://db:5432/app"\npool = 10\n`.
        "secrets" => {
            text + "type: Opaque\ndata:\n  password: aHVudGVyMg==\n  username: YWRtaW4=\n  settings.toml: W2RhdGFiYXNlXQp1cmwgPSAicG9zdGdyZXM6Ly9kYjo1NDMyL2FwcCIKcG9vbCA9IDEwCg==\n"
        }
        "services" => {
            text + &format!(
                "spec:\n  type: ClusterIP\n  selector:\n    app: {app}\n  ports:\n    - name: http\n      port: 80\n      targetPort: http\n"
            )
        }
        _ => text + "spec: {}\n",
    }
}

fn schema() -> Value {
    let quantity = json!({"type": "object", "additionalProperties": {"x-kubernetes-int-or-string": true},
        "description": "Amounts of compute resources, such as cpu and memory."});
    let container = json!({"type": "object", "required": ["name"], "description": "A single application container that you want to run within a pod.", "properties": {
        "name": {"type": "string", "description": "Name of the container. Each container in a pod must have a unique name."},
        "image": {"type": "string", "description": "Container image name."},
        "imagePullPolicy": {"type": "string", "enum": ["Always", "IfNotPresent", "Never"], "description": "When to pull the image. Defaults to Always if the :latest tag is used."},
        "ports": {"type": "array", "items": {"type": "object", "properties": {"name": {"type": "string"}, "containerPort": {"type": "integer"}, "protocol": {"type": "string", "enum": ["TCP", "UDP", "SCTP"]}}}},
        "env": {"type": "array", "items": {"type": "object", "required": ["name"], "properties": {"name": {"type": "string"}, "value": {"type": "string"}, "valueFrom": {"type": "object"}}}},
        "resources": {"type": "object", "properties": {"limits": quantity, "requests": quantity}},
        "readinessProbe": {"type": "object", "properties": {"httpGet": {"type": "object", "properties": {"path": {"type": "string"}, "port": {"x-kubernetes-int-or-string": true}}}, "periodSeconds": {"type": "integer"}, "timeoutSeconds": {"type": "integer"}}}
    }});
    let pod = json!({"type": "object", "properties": {
        "containers": {"type": "array", "items": container, "description": "Containers belonging to the pod."},
        "restartPolicy": {"type": "string", "enum": ["Always", "OnFailure", "Never"], "description": "Restart policy for all containers within the pod."},
        "terminationGracePeriodSeconds": {"type": "integer"},
        "serviceAccountName": {"type": "string"},
        "nodeSelector": {"type": "object", "additionalProperties": {"type": "string"}}
    }});
    let mut spec = json!({
        "replicas": {"type": "integer", "description": "Number of desired pods. Defaults to 1."},
        "revisionHistoryLimit": {"type": "integer", "description": "How many old ReplicaSets to keep so that a rollback is possible."},
        "minReadySeconds": {"type": "integer", "description": "How long a new pod must be ready before it counts as available."},
        "paused": {"type": "boolean", "description": "Whether the deployment is paused."},
        "selector": {"type": "object", "properties": {"matchLabels": {"type": "object", "additionalProperties": {"type": "string"}}}},
        "strategy": {"type": "object", "properties": {"type": {"type": "string", "enum": ["RollingUpdate", "Recreate"]}}},
        "template": {"type": "object", "properties": {"metadata": {"type": "object", "x-kubernetes-preserve-unknown-fields": true}, "spec": pod}}
    });
    if let (Some(spec), Some(pod)) = (spec.as_object_mut(), pod["properties"].as_object()) {
        for (name, value) in pod {
            spec.entry(name.clone()).or_insert_with(|| value.clone());
        }
    }
    json!({"type": "object", "properties": {
        "apiVersion": {"type": "string"}, "kind": {"type": "string"},
        "metadata": {"type": "object", "properties": {
            "name": {"type": "string"}, "namespace": {"type": "string"},
            "labels": {"type": "object", "additionalProperties": {"type": "string"}, "description": "Map of string keys and values that can be used to organize and categorize objects."},
            "annotations": {"type": "object", "additionalProperties": {"type": "string"}}
        }},
        "spec": {"type": "object", "properties": spec},
        "type": {"type": "string"},
        "data": {"type": "object", "additionalProperties": {"type": "string"}},
        "stringData": {"type": "object", "additionalProperties": {"type": "string"}, "description": "Values as plain text, which the cluster encodes into data when it stores them."}
    }})
}

impl DemoServices {
    pub fn new(executor: BackgroundExecutor, lively: bool) -> Self {
        let mut state = State::default();
        state.seed();
        let services = Self {
            executor,
            state: Arc::new(Mutex::new(state)),
            lively,
        };
        if lively {
            services.stir();
        }
        services
    }

    /// Rolls through small changes the way a real cluster does.
    fn stir(&self) {
        let (state, executor) = (Arc::downgrade(&self.state), self.executor.clone());
        self.executor
            .spawn(async move {
                let mut tick = 0u32;
                loop {
                    executor.timer(TICK * 2).await;
                    let Some(state) = state.upgrade() else { return };
                    let mut state = lock(&state);
                    tick += 1;
                    let mut deployments: Vec<_> = state
                        .rows
                        .values()
                        .filter(|object| object.row.object.kind.is("apps", "deployments"))
                        .filter(|object| object.row.status.tone != Tone::Error)
                        .map(|object| object.row.uid.clone())
                        .collect();
                    deployments.sort_unstable();
                    let Some(uid) = deployments
                        .get(hash(&(tick / 2).to_string()) as usize % deployments.len().max(1))
                        .cloned()
                    else {
                        continue;
                    };
                    state.touch(&uid, |object| {
                        let wanted = object.row.pods.map_or(1, |pods| pods.1);
                        if tick.is_multiple_of(2) {
                            object.row.status = Status::new(Tone::Warning, "Updating");
                            object.row.pods = Some((wanted.saturating_sub(1), wanted));
                        } else {
                            object.row.status = Status::new(Tone::Good, "OK");
                            object.row.pods = Some((wanted, wanted));
                        }
                    });
                }
            })
            .detach();
    }

    fn connection(&self, context: ContextId) -> EventStream {
        let executor = self.executor.clone();
        let known = CONTEXTS.iter().find(|known| known.0 == &*context.0);
        let version = known.map(|known| known.2).unwrap_or_default();
        let delay = Duration::from_millis(u64::from(300 + hash(&context.0) % 700));
        stream::once(async move {
            executor.timer(delay).await;
            Event::Connection(if version.is_empty() {
                Connection::Error("dial tcp 192.168.40.12:6443: connect: no route to host".into())
            } else {
                Connection::Connected {
                    version: version.into(),
                    latency_ms: 9 + hash(&context.0) % 30,
                }
            })
        })
        .chain(stream::pending())
        .boxed()
    }

    fn resources(&self, query: ResourceQuery) -> EventStream {
        if query.kind.is_helm_release() {
            let (state, executor) = (self.state.clone(), self.executor.clone());
            return stream::unfold(None::<u64>, move |seen| {
                let (state, executor, query) = (state.clone(), executor.clone(), query.clone());
                async move {
                    loop {
                        if seen.is_some() {
                            executor.timer(TICK).await;
                        }
                        let state = lock(&state);
                        if seen != Some(state.helm_revision) {
                            let snapshot = Event::Snapshot {
                                columns: columns(&query.kind.plural),
                                rows: release_rows(&query.context, &state),
                            };
                            return Some((snapshot, Some(state.helm_revision)));
                        }
                    }
                }
            })
            .boxed();
        }
        let first = lock(&self.state).matches(&query);
        let snapshot = Event::Snapshot {
            columns: columns(&query.kind.plural),
            rows: first
                .values()
                .map(|(_, row)| Arc::new(row.clone()))
                .collect(),
        };
        let (state, executor) = (self.state.clone(), self.executor.clone());
        let changes = stream::unfold(first, move |mut seen| {
            let (state, executor, query) = (state.clone(), executor.clone(), query.clone());
            async move {
                loop {
                    executor.timer(TICK).await;
                    let current = lock(&state).matches(&query);
                    let upserted: Vec<_> = current
                        .iter()
                        .filter(|(uid, (changed, _))| {
                            seen.get(*uid).is_none_or(|old| old.0 != *changed)
                        })
                        .map(|(_, (_, row))| Arc::new(row.clone()))
                        .collect();
                    let removed: Vec<_> = seen
                        .keys()
                        .filter(|uid| !current.contains_key(*uid))
                        .map(|uid| uid.to_string())
                        .collect();
                    seen = current;
                    if !upserted.is_empty() || !removed.is_empty() {
                        return Some((Event::Changes { upserted, removed }, seen));
                    }
                }
            }
        });
        stream::once(async { snapshot }).chain(changes).boxed()
    }

    fn port_forwards(&self) -> EventStream {
        let (state, executor) = (self.state.clone(), self.executor.clone());
        stream::unfold(None::<u64>, move |seen| {
            let (state, executor) = (state.clone(), executor.clone());
            async move {
                loop {
                    let (revision, list) = {
                        let state = lock(&state);
                        (state.forwards_revision, state.forwards.clone())
                    };
                    if seen != Some(revision) {
                        return Some((Event::PortForwards(list), Some(revision)));
                    }
                    executor.timer(TICK).await;
                }
            }
        })
        .boxed()
    }

    fn object(&self, object: ObjectRef) -> EventStream {
        let (state, executor) = (self.state.clone(), self.executor.clone());
        stream::unfold(None::<String>, move |seen| {
            let (state, executor, object) = (state.clone(), executor.clone(), object.clone());
            async move {
                loop {
                    let detail = lock(&state).detail(&object);
                    match detail {
                        Ok(detail) if seen.as_ref() != Some(&detail.resource_version) => {
                            let version = detail.resource_version.clone();
                            return Some((Event::Object(Box::new(detail)), Some(version)));
                        }
                        Err(_) if seen.as_deref() != Some("") => {
                            return Some((Event::ObjectDeleted, Some(String::new())));
                        }
                        _ => executor.timer(TICK).await,
                    }
                }
            }
        })
        .boxed()
    }

    fn logs(&self, query: LogQuery) -> EventStream {
        let executor = self.executor.clone();
        let pods = if query.object.kind.is("", "pods") {
            vec![query.object.name.clone()]
        } else {
            lock(&self.state)
                .pods_of(&query.object)
                .into_iter()
                .map(|pod| pod.object.name)
                .collect()
        };
        let container: Arc<str> = app_of(&query.object).into();
        let line = move |index: u32| {
            let pod = pods.get(index as usize % pods.len().max(1))?.clone();
            let text = match index % 11 {
                3 => "level=warn msg=\"slow query\" duration=812ms table=orders".to_string(),
                7 => "level=error msg=\"upstream timed out\" upstream=ledger attempt=1".into(),
                // Many loggers colour their output, whether or not anyone is looking.
                5 => "\x1b[32mINFO\x1b[0m cache warmed in \x1b[1m42ms\x1b[0m".into(),
                0 => "ready".into(),
                8 => "12:04:31\tINFO\tledger/client.go:88\tretrying\t{\"attempt\": 2}".into(),
                9 => format!(
                    "{{\"level\":\"info\",\"message\":\"order placed\",\"order\":\"{}\",\"customer\":{{\"id\":48213,\"country\":\"NZ\"}},\"items\":[{{\"sku\":\"TEE-BLK-M\",\"quantity\":2}},{{\"sku\":\"MUG-01\",\"quantity\":1}}],\"total\":\"84.50\",\"currency\":\"NZD\",\"trace\":\"{}\"}}",
                    suffix(&index.to_string(), 8),
                    suffix(&format!("trace {index}"), 8)
                ),
                _ => format!(
                    "level=info msg=\"request completed\" status=200 duration={}ms request_id={}",
                    4 + index * 7 % 60,
                    suffix(&index.to_string(), 8)
                ),
            };
            let time = Some(crate::time::now_ms() - i64::from(200u32.saturating_sub(index)) * 900);
            Some(LogLine {
                pod,
                container: container.clone(),
                time,
                text,
            })
        };
        let tail = query.tail.min(200);
        let first = Event::Logs((0..tail).filter_map(&line).collect());
        if !self.lively {
            return stream::once(async { first })
                .chain(stream::pending())
                .boxed();
        }
        stream::once(async { first })
            .chain(stream::unfold(tail, move |index| {
                let (executor, line) = (executor.clone(), line.clone());
                async move {
                    executor.timer(TICK / 2).await;
                    Some((Event::Logs(line(index).into_iter().collect()), index + 1))
                }
            }))
            .boxed()
    }

    /// From the pretend Prometheus (or, in the pretend GKE clusters, Cloud Monitoring), as far
    /// back as asked, unless it is turned off: then six hours, as if recorded.
    fn metrics(&self, object: ObjectRef, range: i64, prometheus: Option<String>) -> EventStream {
        let prometheus = match prometheus.as_deref().map(str::trim) {
            Some(off) if off.eq_ignore_ascii_case("off") => None,
            Some(named) if !named.is_empty() => Some(format!("Prometheus at {named}")),
            // The pretend GKE clusters have Cloud Monitoring, as real ones do.
            _ if object.context.0.starts_with("gke-") => Some("Google Cloud Monitoring".into()),
            _ => Some("Prometheus at monitoring/prometheus".to_string()),
        };
        let (step, points) = match &prometheus {
            Some(_) => {
                let step = (range / 240).max(15);
                (step, range / step + 1)
            }
            None => (30, 240),
        };
        let executor = self.executor.clone();
        let lively = self.lively;
        let pods = if object.kind.is("", "pods") {
            1.
        } else {
            lock(&self.state).pods_of(&object).len() as f64
        };
        let seed = f64::from(hash(&key(&object)) % 100) / 10.;
        stream::unfold(true, move |first| {
            let (executor, prometheus) = (executor.clone(), prometheus.clone());
            async move {
                if !first {
                    if !lively {
                        futures::future::pending::<()>().await;
                    }
                    executor.timer(Duration::from_secs(15)).await;
                }
                let end = now() / step * step;
                let samples = (0..points)
                    .map(|index| {
                        let time = end - (points - 1 - index) * step;
                        let at = time as f64 / 600. + seed;
                        let wave = at.sin() * 0.5 + (at * 2.7).sin() * 0.3 + (at * 9.1).sin() * 0.2;
                        // The limits were raised 25 minutes ago, after a slow afternoon.
                        let raised = time >= now() - 25 * 60;
                        Sample {
                            time,
                            cpu: pods * (0.16 + wave * 0.06),
                            memory: pods * 1_048_576. * (205. + wave * 14.),
                            allotted: Some(Allotted {
                                cpu_request: Some(pods * 0.25),
                                cpu_limit: Some(pods * if raised { 1. } else { 0.5 }),
                                memory_request: Some(pods * 268_435_456.),
                                memory_limit: Some(
                                    pods * if raised { 536_870_912. } else { 402_653_184. },
                                ),
                            }),
                        }
                    })
                    .collect();
                let snapshot = MetricsSnapshot {
                    samples,
                    cpu_request: Some(pods * 0.25),
                    cpu_limit: Some(pods),
                    memory_request: Some(pods * 268_435_456.),
                    memory_limit: Some(pods * 536_870_912.),
                    unavailable: (pods == 0.)
                        .then(|| "No running pods, so there is no usage to chart.".into()),
                    source: prometheus,
                };
                Some((Event::Metrics(snapshot), false))
            }
        })
        .boxed()
    }

    /// Echoes input and answers a couple of commands.
    fn shell(&self, session: String, prompt: String, host: &'static Pretend) -> EventStream {
        let (sender, input) = mpsc::unbounded();
        lock(&self.state).shells.insert(session, sender);
        let (mut output, events) = mpsc::channel(16);
        self.executor
            .spawn(async move {
                let mut input = input;
                let mut line = String::new();
                output
                    .send(Event::ShellOutput(prompt.clone().into_bytes()))
                    .await
                    .ok();
                while let Some(data) = input.next().await {
                    let mut reply = String::new();
                    for character in String::from_utf8_lossy(&data).chars() {
                        match character {
                            '\r' => {
                                let result = match line.trim() {
                                    "" => String::new(),
                                    "ls" => host.listing.into(),
                                    "whoami" => format!("{}\r\n", host.user),
                                    "exit" => {
                                        output.send(Event::ShellExited(None)).await.ok();
                                        return;
                                    }
                                    other => format!("sh: {other}: not found\r\n"),
                                };
                                reply += &format!("\r\n{result}{prompt}");
                                line.clear();
                            }
                            '\x7f' if line.pop().is_some() => reply += "\x08 \x08",
                            character if !character.is_control() => {
                                line.push(character);
                                reply.push(character);
                            }
                            _ => {}
                        }
                    }
                    if output
                        .send(Event::ShellOutput(reply.into_bytes()))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            })
            .detach();
        events.boxed()
    }
}

/// What a pretend shell answers with.
struct Pretend {
    user: &'static str,
    listing: &'static str,
}

const CONTAINER_SHELL: Pretend = Pretend {
    user: "app",
    listing: "\x1b[34mbin\x1b[0m  \x1b[34mconfig\x1b[0m  server\r\n",
};

const NODE_SHELL: Pretend = Pretend {
    user: "root",
    listing: "\x1b[34mbin\x1b[0m  \x1b[34metc\x1b[0m  \x1b[34mhome\x1b[0m  \x1b[34mvar\x1b[0m\r\n",
};

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

fn answer(state: &mut State, request: Request) -> Result<Response, ServiceError> {
    match request {
        Request::Capabilities => Ok(Response::Capabilities(Capabilities {
            edit: true,
            shell: true,
            // Pretended on the desktop; a browser has no ports to offer.
            port_forward: !cfg!(target_family = "wasm"),
            install_extensions: false,
        })),
        Request::ExtensionStore => Ok(Response::Listings(
            std::iter::once(store::Listing::built_in(&helm_extension(), true))
                .chain(demo_listings().into_iter().map(|mut listing| {
                    listing.installed = state.installed.get(&listing.entry.id).cloned();
                    listing
                }))
                .collect(),
        )),
        Request::InstallExtension { id, version, .. } => {
            state.installed.insert(id, version);
            Ok(Response::Installed(store::Installed::Loaded))
        }
        Request::UninstallExtension { id } => match state.installed.remove(&id) {
            Some(_) => Ok(Response::Done),
            None => Err(ServiceError::new(
                ErrorKind::NotFound,
                format!("{id} isn't installed"),
            )),
        },
        Request::Extension(call) => Err(ServiceError::new(
            ErrorKind::NotFound,
            format!("There is no extension called {} here", call.extension),
        )),
        Request::HelmRelease { object } => release_detail(&object, state),
        Request::HelmRollback { object, revision } => {
            release_detail(&object, state)?;
            let key = (
                object.context.clone(),
                object.namespace.to_string(),
                object.name.to_string(),
            );
            state.helm.entry(key).or_default().rollbacks.push(revision);
            state.helm_revision += 1;
            Ok(Response::Done)
        }
        Request::HelmUninstall { object } => {
            release_detail(&object, state)?;
            let key = (
                object.context.clone(),
                object.namespace.to_string(),
                object.name.to_string(),
            );
            state.helm.entry(key).or_default().uninstalled = true;
            state.helm_revision += 1;
            Ok(Response::Done)
        }
        Request::StartPortForward(spec) => state.start_forward(spec),
        Request::StopPortForward { id } => {
            let before = state.forwards.len();
            state.forwards.retain(|forward| forward.id != id);
            if state.forwards.len() == before {
                let message = "That port is no longer being forwarded";
                return Err(ServiceError::new(ErrorKind::NotFound, message));
            }
            state.forwards_revision += 1;
            Ok(Response::Done)
        }
        Request::ListContexts => Ok(Response::Contexts(
            CONTEXTS
                .iter()
                .map(|(name, source, ..)| ContextInfo {
                    id: (*name).into(),
                    cluster: (*name).into(),
                    server: format!("https://{name}.example.com"),
                    source: (*source).into(),
                })
                .collect(),
        )),
        Request::Discover { .. } => Ok(Response::Kinds(
            KINDS
                .iter()
                .map(|kind| Kind {
                    id: kind.id(),
                    name: kind.name.into(),
                    namespaced: kind.namespaced,
                    custom: kind.group.contains('.') && !kind.group.ends_with("k8s.io"),
                })
                .collect(),
        )),
        Request::GetObject { object } => Ok(Response::Object(Box::new(state.detail(&object)?))),
        Request::Schema { .. } => Ok(Response::Schema(Arc::new(schema()))),
        Request::Apply {
            object,
            manifest,
            resource_version,
            dry_run,
        } => {
            let mut detail = state.detail(&object)?;
            if detail.resource_version != resource_version {
                let message = "The object has been modified since you started editing";
                return Err(ServiceError::new(ErrorKind::Conflict, message));
            }
            detail.manifest = manifest.clone();
            if !dry_run {
                state.touch(&key(&object), |object| object.manifest = Some(manifest));
                let replicas = detail
                    .manifest
                    .lines()
                    .find_map(|line| line.strip_prefix("  replicas: "));
                if let Some(replicas) = replicas.and_then(|value| value.trim().parse().ok())
                    && Some(replicas) != detail.replicas
                {
                    state.set_pods(&object, replicas);
                }
                detail = state.detail(&object)?;
            }
            Ok(Response::Applied(Box::new(detail)))
        }
        Request::Create {
            context,
            kind,
            manifest,
            dry_run,
        } => state.create(context, &kind, &manifest, dry_run),
        Request::Delete { object } => {
            state.detail(&object)?;
            let pods = state.pods_of(&object);
            for uid in pods
                .iter()
                .map(|pod| pod.uid.to_string())
                .chain([key(&object)])
            {
                state.rows.remove(uid.as_str());
            }
            Ok(Response::Done)
        }
        Request::Scale { object, replicas } => {
            state.detail(&object)?;
            state.set_pods(&object, replicas);
            Ok(Response::Done)
        }
        Request::Restart { object } => {
            state.detail(&object)?;
            state.event(&object, "Normal", "Restarted", "Rolling restart requested");
            Ok(Response::Done)
        }
        Request::SetSuspended { object, suspended }
        | Request::SetCordoned {
            object,
            cordoned: suspended,
        } => {
            state.detail(&object)?;
            state.touch(&key(&object), |object| object.suspended = suspended);
            Ok(Response::Done)
        }
        Request::Trigger { object } => state.trigger(&object),
        Request::Drain { object } => state.drain(&object),
        Request::ShellInput { session, data } => {
            if let Some(shell) = state.shells.get(&session) {
                shell.unbounded_send(data).ok();
            }
            Ok(Response::Done)
        }
        Request::ShellResize { .. } => Ok(Response::Done),
    }
}

impl Services for DemoServices {
    fn request(&self, request: Request) -> BoxFuture<'static, Result<Response, ServiceError>> {
        let state = self.state.clone();
        async move { answer(&mut lock(&state), request) }.boxed()
    }

    fn subscribe(&self, topic: Topic) -> EventStream {
        match topic {
            Topic::Connection { context } => self.connection(context),
            Topic::Resources(query) => self.resources(query),
            Topic::Object { object } => self.object(object),
            Topic::Logs(query) => self.logs(query),
            Topic::Metrics {
                object,
                range,
                prometheus,
            } => self.metrics(object, range, prometheus),
            Topic::Shell { session, pod, .. } => {
                let prompt = format!("\x1b[32m{pod}\x1b[0m:/app$ ");
                self.shell(session, prompt, &CONTAINER_SHELL)
            }
            Topic::NodeShell { session, node, .. } => {
                let prompt = format!("\x1b[31mroot@{node}\x1b[0m:~# ");
                self.shell(session, prompt, &NODE_SHELL)
            }
            Topic::PortForwards => self.port_forwards(),
            // Helm comes with kubeslop, as an extension.
            Topic::Extensions => Box::pin(
                futures::stream::iter([Event::Extensions(vec![helm_extension()])])
                    .chain(futures::stream::pending()),
            ),
        }
    }
}

/// The Helm extension, as a backend says it has it.
pub fn helm_extension() -> services_api::ExtensionInfo {
    services_api::ExtensionInfo {
        id: services_api::HELM_EXTENSION.into(),
        name: "Helm".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        contributions: Vec::new(),
    }
}

/// What the made-up store offers.
fn demo_listings() -> Vec<store::Listing> {
    let manifest = |id: &str, name: &str, rules: Vec<Rule>| Manifest {
        id: id.into(),
        name: name.into(),
        version: "0.1.0".into(),
        owner: "LaSpruca".into(),
        permissions: Permissions {
            kubernetes: rules,
            secrets: false,
            ..Permissions::default()
        },
        ..Manifest::default()
    };
    let rule = |group: &str, resources: &[&str], verbs: &[&str]| Rule {
        api_groups: vec![group.into()],
        resources: resources.iter().map(|item| item.to_string()).collect(),
        verbs: verbs.iter().map(|item| item.to_string()).collect(),
    };
    let listing = |manifest: Manifest,
                   description: &str,
                   keywords: &[&str],
                   detect: Vec<store::Detect>| store::Listing {
        store: "kubeslop".into(),
        installed: None,
        entry: store::IndexEntry {
            id: manifest.id.clone(),
            name: manifest.name.clone(),
            owner: manifest.owner.clone(),
            description: description.into(),
            homepage: String::new(),
            keywords: keywords.iter().map(|item| item.to_string()).collect(),
            detect,
            public_key: Some("ssh-ed25519 AAAA".into()),
            versions: vec![store::IndexVersion {
                version: manifest.version.clone(),
                package: String::new(),
                signature: None,
                manifest,
            }],
        },
    };
    vec![
        listing(
            manifest(
                "nz.laspruca.kubeslop.argocd",
                "Argo CD",
                vec![rule("argoproj.io", &["applications"], &["get", "patch"])],
            ),
            "Sync, refresh and inspect Argo CD Applications.",
            &["gitops", "argo", "sync"],
            vec![store::Detect::Kind(KindMatch::new(
                "argoproj.io",
                "applications",
            ))],
        ),
        listing(
            manifest(
                "nz.laspruca.kubeslop.certificates",
                "Certificates",
                vec![rule(
                    "cert-manager.io",
                    &["certificates", "certificaterequests"],
                    &["get", "list"],
                )],
            ),
            "When cert-manager's certificates run out, and why they didn't renew.",
            &["tls", "cert-manager"],
            vec![store::Detect::Kind(KindMatch::new(
                "cert-manager.io",
                "certificates",
            ))],
        ),
    ]
}
