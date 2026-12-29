//! Helm releases, read from the Secrets Helm 3 keeps them in, so no `helm` is needed. Each
//! revision is a Secret labelled `owner=helm`, holding the release as gzipped JSON in base64
//! (inside the Secret's own base64).

use std::{
    collections::{BTreeMap, HashMap},
    io::Read as _,
    pin::pin,
    sync::Arc,
    time::Duration,
};

use base64::{Engine as _, prelude::BASE64_STANDARD};
use flate2::read::GzDecoder;
use futures::{StreamExt as _, stream};
use jiff::Timestamp;
use k8s_openapi::api::core::v1::Secret;
use kube::{
    Api,
    api::{ListParams, PartialObjectMeta},
    runtime::{WatchStreamExt as _, watcher},
};
use serde_json::{Map, Value};
use services_api::{
    Column, ContextId, ErrorKind, Event, HelmRelease, HelmRevision, Kind, KindId, ObjectRef,
    ResourceQuery, Row, ServiceError, Status, Tone,
};
use tokio::{sync::mpsc, time::timeout};

use crate::cluster::{Cluster, error};

const LABELS: &str = "owner=helm";
/// Changes that come together are shown together.
const BATCH: Duration = Duration::from_millis(150);
/// Releases are small once unpacked, but a crafted one needn't be.
const LARGEST_RELEASE: u64 = 64 << 20;
const FETCHES_AT_ONCE: usize = 8;

/// The made-up kind releases are listed as.
/// Helm releases, as an extension: built in, since it needs the `helm` command, and installed
/// unless it is taken away. Its views are kubeslop's own, so it adds nothing through the
/// extension interface; being loaded is what shows them.
#[derive(Clone, Copy, Debug, Default)]
pub struct Helm;

impl kubeslop_extension::Extension for Helm {
    fn info(&self) -> services_api::ExtensionInfo {
        services_api::ExtensionInfo {
            id: services_api::HELM_EXTENSION.into(),
            name: "Helm".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            contributions: Vec::new(),
        }
    }

    fn render(
        &self,
        _: &dyn kubeslop_extension::Host,
        _: &kubeslop_extension::Target,
        view: &str,
        _: &Value,
    ) -> Result<services_api::UiNode, ServiceError> {
        Err(kubeslop_extension::unknown("view", view))
    }

    fn invoke(
        &self,
        _: &dyn kubeslop_extension::Host,
        _: &kubeslop_extension::Target,
        action: &str,
        _: &Value,
    ) -> Result<services_api::ActionResult, ServiceError> {
        Err(kubeslop_extension::unknown("action", action))
    }
}

pub fn kind() -> Kind {
    Kind {
        id: KindId::helm_release(),
        name: "HelmRelease".into(),
        namespaced: true,
        custom: false,
    }
}

fn columns() -> Vec<Column> {
    ["Chart", "Version", "App version", "Revision"]
        .into_iter()
        .map(Column::text)
        .collect()
}

/// Lists releases as of their latest revision, and keeps the list up to date. Only the
/// Secrets' labels are watched; a revision is read in full once, when it becomes the latest.
pub async fn releases(cluster: Arc<Cluster>, query: ResourceQuery, events: mpsc::Sender<Event>) {
    let client = match cluster.client().await {
        Ok(client) => client,
        Err(error) => {
            events.send(Event::Failed(error)).await.ok();
            return;
        }
    };
    // Only their metadata: whole Secrets would hold every revision in memory.
    let api: Api<PartialObjectMeta<Secret>> = match &query.namespace {
        Some(namespace) => Api::namespaced(client.clone(), namespace),
        None => Api::all(client.clone()),
    };
    let config = watcher::Config::default().labels(LABELS);
    let mut changes = pin!(watcher(api, config).default_backoff());
    let mut known: HashMap<String, PartialObjectMeta<Secret>> = HashMap::new();
    let mut listing: Option<HashMap<String, PartialObjectMeta<Secret>>> = None;
    let mut ready = false;
    // Rows by the Secret and version they were read from.
    let mut read: HashMap<String, (String, Arc<Row>)> = HashMap::new();
    loop {
        let Some(first) = changes.next().await else {
            return;
        };
        let mut batch = vec![first];
        while let Ok(Some(change)) = timeout(BATCH, changes.next()).await {
            batch.push(change);
        }
        for change in batch {
            match change {
                Ok(watcher::Event::Init) => listing = Some(HashMap::new()),
                Ok(watcher::Event::InitApply(secret)) => {
                    if let Some(listing) = &mut listing {
                        listing.insert(secret_key(&secret), secret);
                    }
                }
                Ok(watcher::Event::InitDone) => {
                    known = listing.take().unwrap_or_default();
                    ready = true;
                }
                Ok(watcher::Event::Apply(secret)) => {
                    known.insert(secret_key(&secret), secret);
                }
                Ok(watcher::Event::Delete(secret)) => {
                    known.remove(&secret_key(&secret));
                }
                Err(failure) => {
                    let failure = watch_error(failure);
                    if events.send(Event::Failed(failure)).await.is_err() {
                        return;
                    }
                }
            }
        }
        if !ready {
            continue;
        }
        let latest = latest_revisions(known.values());
        let missing: Vec<_> = latest
            .iter()
            .filter(|secret| {
                read.get(&secret_key(secret)).is_none_or(|(version, _)| {
                    Some(version) != secret.metadata.resource_version.as_ref()
                })
            })
            .map(|secret| {
                let namespace = secret.metadata.namespace.clone().unwrap_or_default();
                let name = secret.metadata.name.clone().unwrap_or_default();
                (secret_key(secret), namespace, name)
            })
            .collect();
        let fetched: Vec<_> = stream::iter(missing)
            .map(|(key, namespace, name)| {
                let api: Api<Secret> = Api::namespaced(client.clone(), &namespace);
                async move { (key, api.get(&name).await) }
            })
            .buffer_unordered(FETCHES_AT_ONCE)
            .collect()
            .await;
        for (key, secret) in fetched {
            // Gone already, or unreadable: it is left out until it changes.
            let Ok(secret) = secret else { continue };
            let Ok(release) = decode(&secret) else {
                log::warn!("the Helm release in {key} could not be read");
                continue;
            };
            let version = secret.metadata.resource_version.clone().unwrap_or_default();
            read.insert(key, (version, Arc::new(row(&cluster.context, &release))));
        }
        let keys: Vec<_> = latest.iter().map(|secret| secret_key(secret)).collect();
        read.retain(|key, _| keys.contains(key));
        let mut rows: Vec<_> = read.values().map(|(_, row)| row.clone()).collect();
        rows.sort_by(|a, b| a.uid.cmp(&b.uid));
        let snapshot = Event::Snapshot {
            columns: columns(),
            rows,
        };
        if events.send(snapshot).await.is_err() {
            return;
        }
    }
}

fn watch_error(failure: watcher::Error) -> ServiceError {
    let mut failure = match failure {
        watcher::Error::InitialListFailed(cause)
        | watcher::Error::WatchStartFailed(cause)
        | watcher::Error::WatchFailed(cause) => error(&cause),
        other => ServiceError::new(ErrorKind::Other, other.to_string()),
    };
    if failure.kind == ErrorKind::Forbidden {
        failure.message = "Helm keeps releases in Secrets, which you may not read here.".into();
    }
    failure
}

fn secret_key(secret: &PartialObjectMeta<Secret>) -> String {
    format!(
        "{}/{}",
        secret.metadata.namespace.as_deref().unwrap_or_default(),
        secret.metadata.name.as_deref().unwrap_or_default()
    )
}

fn label<'a>(secret: &'a PartialObjectMeta<Secret>, key: &str) -> Option<&'a str> {
    secret
        .metadata
        .labels
        .as_ref()?
        .get(key)
        .map(String::as_str)
}

/// The newest revision of each release.
fn latest_revisions<'a>(
    secrets: impl Iterator<Item = &'a PartialObjectMeta<Secret>>,
) -> Vec<&'a PartialObjectMeta<Secret>> {
    let mut newest: BTreeMap<(&str, &str), (u32, &PartialObjectMeta<Secret>)> = BTreeMap::new();
    for secret in secrets {
        let (Some(name), Some(version)) = (
            label(secret, "name"),
            label(secret, "version").and_then(|version| version.parse::<u32>().ok()),
        ) else {
            continue;
        };
        let namespace = secret.metadata.namespace.as_deref().unwrap_or_default();
        let entry = newest.entry((namespace, name)).or_insert((version, secret));
        if version > entry.0 {
            *entry = (version, secret);
        }
    }
    newest.into_values().map(|(_, secret)| secret).collect()
}

/// The release a Secret holds.
fn decode(secret: &Secret) -> Result<Value, String> {
    let data = secret
        .data
        .as_ref()
        .and_then(|data| data.get("release"))
        .ok_or("it holds no release")?;
    let packed = BASE64_STANDARD
        .decode(data.0.trim_ascii())
        .map_err(|error| error.to_string())?;
    let json = if packed.starts_with(&[0x1f, 0x8b]) {
        let mut json = Vec::new();
        GzDecoder::new(packed.as_slice())
            .take(LARGEST_RELEASE)
            .read_to_end(&mut json)
            .map_err(|error| error.to_string())?;
        json
    } else {
        packed
    };
    serde_json::from_slice(&json).map_err(|error| error.to_string())
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_string()
}

fn time(value: &Value) -> Option<i64> {
    let time: Timestamp = value.as_str()?.parse().ok()?;
    Some(time.as_second())
}

fn status(release: &Value) -> Status {
    let status = release["info"]["status"].as_str().unwrap_or_default();
    let (tone, text) = match status {
        "deployed" => (Tone::Good, "Deployed"),
        "failed" => (Tone::Error, "Failed"),
        "pending-install" => (Tone::Warning, "Installing"),
        "pending-upgrade" => (Tone::Warning, "Upgrading"),
        "pending-rollback" => (Tone::Warning, "Rolling back"),
        "uninstalling" => (Tone::Warning, "Uninstalling"),
        "uninstalled" => (Tone::Neutral, "Uninstalled"),
        "superseded" => (Tone::Neutral, "Superseded"),
        "" => (Tone::Neutral, "Unknown"),
        other => (Tone::Neutral, other),
    };
    Status::new(tone, text)
}

fn revision(release: &Value) -> u32 {
    release["version"]
        .as_u64()
        .and_then(|version| u32::try_from(version).ok())
        .unwrap_or_default()
}

fn row(context: &ContextId, release: &Value) -> Row {
    let namespace = text(&release["namespace"]);
    let name = text(&release["name"]);
    let chart = &release["chart"]["metadata"];
    Row {
        uid: format!("helm:{namespace}/{name}").into(),
        object: ObjectRef {
            context: context.clone(),
            kind: KindId::helm_release(),
            kind_name: "HelmRelease".into(),
            namespace: namespace.into(),
            name: name.into(),
        },
        status: status(release),
        created: time(&release["info"]["last_deployed"]).unwrap_or_default(),
        pods: None,
        system: false,
        cells: vec![
            text(&chart["name"]),
            text(&chart["version"]),
            text(&chart["appVersion"]),
            revision(release).to_string(),
        ],
    }
}

/// A release in full, with every revision Helm still keeps.
pub async fn release(cluster: &Cluster, object: &ObjectRef) -> Result<HelmRelease, ServiceError> {
    let api: Api<Secret> = Api::namespaced(cluster.client().await?, &object.namespace);
    let labels = format!("{LABELS},name={}", object.name);
    let secrets = api
        .list(&ListParams::default().labels(&labels))
        .await
        .map_err(|cause| error(&cause))?;
    let mut revisions: Vec<Value> = secrets
        .items
        .iter()
        .filter_map(|secret| decode(secret).ok())
        .collect();
    revisions.sort_by_key(|release| std::cmp::Reverse(revision(release)));
    let Some(latest) = revisions.first() else {
        return Err(ServiceError::new(
            ErrorKind::NotFound,
            "This release no longer exists.",
        ));
    };
    let kinds = cluster.kinds().await?;
    Ok(detail(&object.context, latest, &revisions, &kinds))
}

fn detail(context: &ContextId, latest: &Value, revisions: &[Value], kinds: &[Kind]) -> HelmRelease {
    let chart = &latest["chart"]["metadata"];
    let config = &latest["config"];
    let values = match config {
        Value::Object(fields) if !fields.is_empty() => yaml(config),
        _ => String::new(),
    };
    let mut all_values = latest["chart"]["values"].clone();
    coalesce(&mut all_values, config);
    let manifest = text(&latest["manifest"]);
    let namespace = text(&latest["namespace"]);
    HelmRelease {
        revision: revision(latest),
        status: status(latest),
        chart: text(&chart["name"]),
        chart_version: text(&chart["version"]),
        app_version: text(&chart["appVersion"]),
        description: text(&latest["info"]["description"]),
        first_deployed: time(&latest["info"]["first_deployed"]),
        last_deployed: time(&latest["info"]["last_deployed"]),
        notes: text(&latest["info"]["notes"]),
        values,
        all_values: match &all_values {
            Value::Object(fields) if !fields.is_empty() => yaml(&all_values),
            _ => String::new(),
        },
        resources: resources(context, &namespace, &manifest, kinds),
        manifest,
        history: revisions
            .iter()
            .map(|release| {
                let chart = &release["chart"]["metadata"];
                HelmRevision {
                    revision: revision(release),
                    status: status(release),
                    chart: format!("{}-{}", text(&chart["name"]), text(&chart["version"])),
                    app_version: text(&chart["appVersion"]),
                    updated: time(&release["info"]["last_deployed"]),
                    description: text(&release["info"]["description"]),
                }
            })
            .collect(),
    }
}

fn yaml(value: &Value) -> String {
    serde_yaml::to_string(value).unwrap_or_default()
}

/// The given values over the chart's, as Helm combines them: tables merge, anything else
/// replaces, and `null` takes a default away.
fn coalesce(defaults: &mut Value, given: &Value) {
    let Value::Object(given) = given else {
        return;
    };
    if !defaults.is_object() {
        *defaults = Value::Object(Map::new());
    }
    let Value::Object(defaults) = defaults else {
        return;
    };
    for (key, value) in given {
        match (defaults.get_mut(key), value) {
            (_, Value::Null) => {
                defaults.remove(key);
            }
            (Some(existing @ Value::Object(_)), Value::Object(_)) => coalesce(existing, value),
            _ => {
                defaults.insert(key.clone(), value.clone());
            }
        }
    }
}

/// The objects a manifest describes, where this cluster serves their kinds.
fn resources(
    context: &ContextId,
    namespace: &str,
    manifest: &str,
    kinds: &[Kind],
) -> Vec<ObjectRef> {
    serde_yaml::Deserializer::from_str(manifest)
        .filter_map(|document| {
            let document: Value = serde::Deserialize::deserialize(document).ok()?;
            let api_version = document["apiVersion"].as_str()?;
            let kind_name = document["kind"].as_str()?;
            let name = document["metadata"]["name"].as_str()?;
            let group = api_version.rsplit_once('/').map_or("", |(group, _)| group);
            let kind = kinds
                .iter()
                .find(|kind| &*kind.id.group == group && &*kind.name == kind_name)?;
            let namespace = match kind.namespaced {
                true => document["metadata"]["namespace"]
                    .as_str()
                    .unwrap_or(namespace),
                false => "",
            };
            Some(ObjectRef {
                context: context.clone(),
                kind: kind.id.clone(),
                kind_name: kind.name.clone(),
                namespace: namespace.into(),
                name: name.into(),
            })
        })
        .collect()
}

/// What can be done to a release.
pub enum Change {
    Rollback(u32),
    Uninstall,
}

/// Has `helm` make the change, so its hooks run and objects are updated the way it does it.
pub async fn change(
    cluster: &Cluster,
    object: &ObjectRef,
    change: Change,
) -> Result<(), ServiceError> {
    let (access, _kubeconfig) = cluster.command_line_access()?;
    let mut command = tokio::process::Command::new("helm");
    match change {
        Change::Rollback(revision) => {
            command.args(["rollback", &object.name, &revision.to_string()])
        }
        Change::Uninstall => command.args(["uninstall", &object.name]),
    };
    command
        .args(["--namespace", &object.namespace, "--timeout", "5m"])
        .args(access)
        .stdin(std::process::Stdio::null());
    let output = command.output().await.map_err(|error| {
        let message = match error.kind() {
            std::io::ErrorKind::NotFound => {
                "This needs helm, which isn't installed where kubeslop runs.".to_string()
            }
            _ => format!("helm couldn't be started: {error}"),
        };
        ServiceError::new(ErrorKind::Other, message)
    })?;
    if output.status.success() {
        return Ok(());
    }
    Err(ServiceError::new(
        ErrorKind::Other,
        helm_error(&String::from_utf8_lossy(&output.stderr)),
    ))
}

/// What helm said went wrong, without its log lines and prefix.
fn helm_error(stderr: &str) -> String {
    let lines: Vec<_> = stderr
        .lines()
        .map(str::trim)
        .filter(|line| {
            !line.is_empty() && !line.starts_with("level=") && !line.starts_with("WARNING")
        })
        .collect();
    let message = lines
        .iter()
        .rev()
        .find_map(|line| line.strip_prefix("Error: "))
        .map(str::to_string)
        .unwrap_or_else(|| lines.join("\n"));
    match message.is_empty() {
        true => "helm failed without saying why".into(),
        false => message,
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use flate2::{Compression, write::GzEncoder};
    use k8s_openapi::ByteString;
    use serde_json::json;

    use super::*;

    /// A Secret as Helm writes it.
    fn secret(release: &Value) -> Secret {
        let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
        gzip.write_all(release.to_string().as_bytes()).unwrap();
        let packed = BASE64_STANDARD.encode(gzip.finish().unwrap());
        Secret {
            data: Some([("release".to_string(), ByteString(packed.into_bytes()))].into()),
            ..Secret::default()
        }
    }

    fn release(version: u64, status: &str) -> Value {
        json!({
            "name": "web",
            "namespace": "shop",
            "version": version,
            "info": {
                "first_deployed": "2026-12-01T10:00:00.123456789+13:00",
                "last_deployed": "2026-12-18T09:30:00Z",
                "status": status,
                "description": "Upgrade complete",
                "notes": "Visit http://web.shop",
            },
            "chart": {
                "metadata": { "name": "web", "version": "1.4.0", "appVersion": "2.0" },
                "values": { "replicas": 1, "image": { "tag": "2.0", "pull": "IfNotPresent" }, "debug": true },
            },
            "config": { "replicas": 3, "image": { "tag": "2.1" }, "debug": null },
            "manifest": "---\n# Source: web/templates/service.yaml\napiVersion: v1\nkind: Service\nmetadata:\n  name: web\n---\napiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: web\n  namespace: other\n---\napiVersion: rbac.authorization.k8s.io/v1\nkind: ClusterRole\nmetadata:\n  name: web-reader\n---\napiVersion: example.com/v1\nkind: Gone\nmetadata:\n  name: x\n",
        })
    }

    fn kinds() -> Vec<Kind> {
        let kind = |group: &str, plural: &str, name: &str, namespaced: bool| Kind {
            id: KindId::new(group, "v1", plural),
            name: name.into(),
            namespaced,
            custom: false,
        };
        vec![
            kind("", "services", "Service", true),
            kind("apps", "deployments", "Deployment", true),
            kind(
                "rbac.authorization.k8s.io",
                "clusterroles",
                "ClusterRole",
                false,
            ),
        ]
    }

    #[test]
    fn releases_are_unpacked_from_their_secrets() {
        let unpacked = decode(&secret(&release(4, "deployed"))).unwrap();
        assert_eq!(unpacked["name"], "web");
        let row = row(&"prod".into(), &unpacked);
        assert_eq!(row.cells, ["web", "1.4.0", "2.0", "4"]);
        assert_eq!(row.status, Status::new(Tone::Good, "Deployed"));
        assert_eq!(&*row.object.namespace, "shop");
        assert!(row.object.kind.is_helm_release());
        assert_eq!(
            row.created,
            "2026-12-18T09:30:00Z"
                .parse::<Timestamp>()
                .unwrap()
                .as_second()
        );
        assert!(decode(&Secret::default()).is_err());
    }

    #[test]
    fn detail_shows_values_resources_and_history() {
        let revisions = [release(4, "deployed"), release(3, "superseded")];
        let detail = detail(&"prod".into(), &revisions[0], &revisions, &kinds());
        assert_eq!(detail.revision, 4);
        assert_eq!(detail.notes, "Visit http://web.shop");
        assert!(detail.values.contains("replicas: 3"), "{}", detail.values);
        // The given values win, tables merge, and null takes a default away.
        let all: Value = serde_yaml::from_str(&detail.all_values).unwrap();
        assert_eq!(
            all,
            json!({ "replicas": 3, "image": { "tag": "2.1", "pull": "IfNotPresent" } })
        );
        let resources: Vec<_> = detail
            .resources
            .iter()
            .map(|object| format!("{} {}/{}", object.kind_name, object.namespace, object.name))
            .collect();
        assert_eq!(
            resources,
            [
                "Service shop/web",
                "Deployment other/web",
                "ClusterRole /web-reader"
            ]
        );
        let history: Vec<_> = detail
            .history
            .iter()
            .map(|revision| (revision.revision, revision.status.text.to_string()))
            .collect();
        assert_eq!(history, [(4, "Deployed".into()), (3, "Superseded".into())]);
        assert!(detail.first_deployed.is_some());
    }

    #[test]
    fn helm_errors_are_kept_short() {
        let stderr = "level=WARN msg=\"upgrade failed\" name=web\nError: release: not found\n";
        assert_eq!(helm_error(stderr), "release: not found");
        assert_eq!(helm_error("something odd\n"), "something odd");
        assert_eq!(helm_error(""), "helm failed without saying why");
    }

    #[test]
    fn only_the_newest_revision_of_each_release_is_listed() {
        let secret = |namespace: &str, name: &str, version: &str| {
            let mut secret = PartialObjectMeta::<Secret>::default();
            secret.metadata.namespace = Some(namespace.into());
            secret.metadata.name = Some(format!("sh.helm.release.v1.{name}.v{version}"));
            secret.metadata.labels = Some(
                [("name", name), ("version", version), ("owner", "helm")]
                    .into_iter()
                    .map(|(key, value)| (key.to_string(), value.to_string()))
                    .collect(),
            );
            secret
        };
        let secrets = [
            secret("shop", "web", "9"),
            secret("shop", "web", "10"),
            secret("shop", "db", "1"),
            secret("other", "web", "2"),
        ];
        let mut latest: Vec<_> = latest_revisions(secrets.iter())
            .into_iter()
            .map(secret_key)
            .collect();
        latest.sort();
        assert_eq!(
            latest,
            [
                "other/sh.helm.release.v1.web.v2",
                "shop/sh.helm.release.v1.db.v1",
                "shop/sh.helm.release.v1.web.v10",
            ]
        );
    }
}
