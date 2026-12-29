//! Argo CD Applications: whether they match Git, what they made, and syncing them.
//!
//! Everything goes through the Kubernetes API as the person looking, never through Argo CD's own
//! server: an Application is a custom resource, a sync is a patch to its `operation` field and a
//! refresh is an annotation, so the cluster's RBAC decides who may do which. Sync and refresh are
//! actions on every Application, and on its Sync tab, which also shows how a sync is going.

use std::collections::{BTreeMap, BTreeSet};

use kubeslop_extension::{
    ActionResult, Button, Contribution, Error, ErrorKind, Extension, ExtensionInfo, Field,
    FieldKind, Host, HostExt as _, KindId, KindMatch, ObjectAction, ObjectRef, ObjectTab, Target,
    Tone, UiNode, Value, json, unknown,
};

pub const ID: &str = "nz.laspruca.kubeslop.argocd";
const GROUP: &str = "argoproj.io";
const APPLICATIONS: &str = "applications";
const REFRESH: &str = "argocd.argoproj.io/refresh";
/// How many past syncs the history shows.
const HISTORY: usize = 5;

#[derive(Default)]
pub struct ArgoCd;

impl Extension for ArgoCd {
    fn info(&self) -> ExtensionInfo {
        let applications = || KindMatch::new(GROUP, APPLICATIONS);
        ExtensionInfo {
            id: ID.into(),
            name: "Argo CD".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            contributions: vec![
                Contribution::ObjectTab(ObjectTab {
                    kind: applications(),
                    title: "Sync".into(),
                    view: "sync".into(),
                }),
                Contribution::Action(ObjectAction {
                    kind: applications(),
                    title: "Sync".into(),
                    action: "sync".into(),
                    confirm: Some(
                        "Sync this Application with Git? Its Sync tab has prune, dry run and \
                         revision options."
                            .into(),
                    ),
                    mutates: true,
                }),
                Contribution::Action(ObjectAction {
                    kind: applications(),
                    title: "Refresh".into(),
                    action: "refresh".into(),
                    confirm: None,
                    mutates: true,
                }),
            ],
        }
    }

    fn render(
        &self,
        host: &dyn Host,
        target: &Target,
        view: &str,
        _: &Value,
    ) -> Result<UiNode, Error> {
        match view {
            "sync" => {
                let object = target.object()?;
                let application = host.get_object(object)?;
                let kinds = Plurals::discover(host, object, &application);
                Ok(sync_view(object, &application, &kinds, &host.config()))
            }
            _ => Err(unknown("view", view)),
        }
    }

    fn invoke(
        &self,
        host: &dyn Host,
        target: &Target,
        action: &str,
        input: &Value,
    ) -> Result<ActionResult, Error> {
        let object = target.object()?;
        match action {
            "sync" => {
                let application = host.get_object(object)?;
                if let Some(busy) = busy(&application) {
                    return Err(Error::new(ErrorKind::Conflict, busy));
                }
                let patch = sync_patch(&application, input);
                host.merge_patch(
                    &object.context,
                    &kubeslop_extension::object_path(object),
                    patch,
                )?;
                let dry = input["dryRun"].as_bool().unwrap_or(false);
                let message = match dry {
                    true => format!(
                        "Started a dry run of {}. Its Sync tab shows how it goes.",
                        object.name
                    ),
                    false => format!(
                        "Started syncing {}. Its Sync tab shows how it goes.",
                        object.name
                    ),
                };
                Ok(ActionResult::said(Tone::Good, message))
            }
            "refresh" | "hard-refresh" => {
                let how = if action == "refresh" {
                    "normal"
                } else {
                    "hard"
                };
                let patch = json!({ "metadata": { "annotations": { REFRESH: how } } });
                host.merge_patch(
                    &object.context,
                    &kubeslop_extension::object_path(object),
                    patch,
                )?;
                let message = match how {
                    "hard" => format!(
                        "Asked Argo CD to refresh {} and clear its cache",
                        object.name
                    ),
                    _ => format!("Asked Argo CD to refresh {}", object.name),
                };
                Ok(ActionResult::said(Tone::Good, message))
            }
            _ => Err(unknown("action", action)),
        }
    }
}

/// The operation Argo CD's controller picks up and runs, as `argocd app sync` writes it. With
/// no input, as from the Sync action, it is a plain sync to the target revision.
fn sync_patch(application: &Value, input: &Value) -> Value {
    let spec = &application["spec"];
    let mut sync = json!({
        "prune": input["prune"].as_bool().unwrap_or(false),
        "dryRun": input["dryRun"].as_bool().unwrap_or(false),
    });
    match spec["sources"]
        .as_array()
        .filter(|_| spec["source"].is_null())
    {
        // Each source syncs to its own target, as there is no one revision to type.
        Some(sources) => {
            let revisions = sources
                .iter()
                .map(|source| source["targetRevision"].as_str().unwrap_or("HEAD"))
                .collect::<Vec<_>>();
            sync["revisions"] = json!(revisions);
        }
        None => {
            let typed = input["revision"]
                .as_str()
                .map(str::trim)
                .unwrap_or_default();
            let revision = match typed {
                "" => spec["source"]["targetRevision"].as_str().unwrap_or("HEAD"),
                typed => typed,
            };
            sync["revision"] = json!(revision);
        }
    }
    if let Some(options) = spec["syncPolicy"]["syncOptions"].as_array() {
        sync["syncOptions"] = Value::Array(options.clone());
    }
    json!({
        "operation": {
            "initiatedBy": { "username": "kubeslop" },
            "info": [{ "name": "Reason", "value": "Synced from kubeslop" }],
            "sync": sync,
        }
    })
}

/// The application's only source, or the first of several.
fn source(spec: &Value) -> &Value {
    match &spec["source"] {
        Value::Null => &spec["sources"][0],
        source => source,
    }
}

fn multi_source(spec: &Value) -> bool {
    spec["source"].is_null() && spec["sources"].is_array()
}

fn phase(application: &Value) -> Option<&str> {
    application["status"]["operationState"]["phase"].as_str()
}

/// Why a sync can't start now: one is running, or asked for and not yet picked up.
fn busy(application: &Value) -> Option<&'static str> {
    if phase(application) == Some("Running") {
        return Some(
            "A sync is already running. Wait for it to finish, or terminate it in Argo CD.",
        );
    }
    if !application["operation"].is_null() {
        return Some("A sync has been asked for, and Argo CD hasn't started it yet.");
    }
    None
}

fn sync_tone(status: &str) -> Tone {
    match status {
        "Synced" => Tone::Good,
        "OutOfSync" => Tone::Warning,
        _ => Tone::Neutral,
    }
}

fn health_tone(status: &str) -> Tone {
    match status {
        "Healthy" => Tone::Good,
        "Degraded" => Tone::Error,
        "Missing" => Tone::Warning,
        _ => Tone::Neutral,
    }
}

fn text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn sync_view(object: &ObjectRef, application: &Value, plurals: &Plurals, config: &Value) -> UiNode {
    let spec = &application["spec"];
    let status = &application["status"];
    let sync = status["sync"]["status"].as_str().unwrap_or("Unknown");
    let health = status["health"]["status"].as_str().unwrap_or("Unknown");
    let mut parts = vec![UiNode::Columns(vec![
        UiNode::status(sync_tone(sync), sync),
        UiNode::status(health_tone(health), health),
    ])];

    let operation = &status["operationState"];
    if let Some(phase) = operation["phase"].as_str() {
        let tone = match phase {
            "Succeeded" => Tone::Good,
            "Failed" | "Error" => Tone::Error,
            _ => Tone::Neutral,
        };
        let message = text(&operation["message"]);
        let mut said = match message.as_str() {
            "" => format!("Last operation: {phase}"),
            message => format!("Last operation: {phase}. {message}"),
        };
        if phase == "Running" {
            said = match progress(operation) {
                Some((done, all)) => format!("Syncing: {done} of {all} resources done. {message}"),
                None => format!("Syncing. {message}"),
            };
            said = said.trim_end().to_string();
        }
        if tone == Tone::Error || phase == "Running" {
            parts.push(UiNode::Banner { tone, text: said });
        }
    }
    if phase(application) != Some("Running") && !application["operation"].is_null() {
        parts.push(UiNode::Banner {
            tone: Tone::Neutral,
            text: "A sync has been asked for. Waiting for Argo CD to start it.".into(),
        });
    }
    for condition in status["conditions"].as_array().into_iter().flatten() {
        let kind = text(&condition["type"]);
        let tone = match kind.ends_with("Error") {
            true => Tone::Error,
            false => Tone::Warning,
        };
        parts.push(UiNode::Banner {
            tone,
            text: format!("{kind}: {}", text(&condition["message"])),
        });
    }

    let multi = multi_source(spec);
    let source = source(spec);
    let target_revision = source["targetRevision"].as_str().unwrap_or("HEAD");
    let mut facts: Vec<(String, UiNode)> = vec![];
    if multi {
        let synced = status["sync"]["revisions"].as_array();
        for (index, source) in spec["sources"].as_array().into_iter().flatten().enumerate() {
            let what = source["chart"]
                .as_str()
                .or(source["path"].as_str())
                .map(|what| format!(" {what}"))
                .unwrap_or_default();
            let target = source["targetRevision"].as_str().unwrap_or("HEAD");
            let mut line = format!("{}{what} at {target}", text(&source["repoURL"]));
            if let Some(revision) = synced.and_then(|synced| synced.get(index)?.as_str()) {
                line.push_str(&format!(", synced {}", short(revision)));
            }
            facts.push((format!("Source {}", index + 1), UiNode::text(line)));
        }
    } else {
        facts.push(("Repository".into(), UiNode::text(text(&source["repoURL"]))));
        for (label, field) in [("Path", "path"), ("Chart", "chart")] {
            if let Some(value) = source[field].as_str() {
                facts.push((label.into(), UiNode::text(value)));
            }
        }
        facts.push(("Target".into(), UiNode::text(target_revision)));
        if let Some(revision) = status["sync"]["revision"].as_str() {
            facts.push(("Synced revision".into(), UiNode::text(short(revision))));
        }
    }
    let destination = &spec["destination"];
    let cluster = destination["name"]
        .as_str()
        .or(destination["server"].as_str())
        .unwrap_or("this cluster");
    let place = match destination["namespace"].as_str() {
        Some(namespace) => format!("{namespace} on {cluster}"),
        None => cluster.to_string(),
    };
    facts.push(("Destination".into(), UiNode::text(place)));
    facts.push((
        "Project".into(),
        UiNode::text(spec["project"].as_str().unwrap_or("default")),
    ));
    let automated = &spec["syncPolicy"]["automated"];
    let policy = match automated {
        Value::Null => "Manual".to_string(),
        automated => {
            let mut words = vec!["Automated"];
            if automated["prune"].as_bool() == Some(true) {
                words.push("prunes");
            }
            if automated["selfHeal"].as_bool() == Some(true) {
                words.push("heals itself");
            }
            match words.as_slice() {
                [only] => only.to_string(),
                [first, rest @ ..] => format!("{first}: {}", rest.join(", ")),
                [] => String::new(),
            }
        }
    };
    facts.push(("Sync policy".into(), UiNode::text(policy)));
    if let (Some(phase), Some(finished)) = (
        operation["phase"].as_str(),
        operation["finishedAt"].as_str(),
    ) {
        let tone = match phase {
            "Succeeded" => Tone::Good,
            "Failed" | "Error" => Tone::Error,
            _ => Tone::Neutral,
        };
        let by = operation["operation"]["initiatedBy"]["username"]
            .as_str()
            .map(|by| format!(" by {by}"))
            .or_else(|| {
                (operation["operation"]["initiatedBy"]["automated"] == true)
                    .then(|| " automatically".to_string())
            })
            .unwrap_or_default();
        facts.push((
            "Last sync".into(),
            UiNode::Columns(vec![
                UiNode::status(tone, phase),
                UiNode::text(format!("{finished}{by}")),
            ]),
        ));
    }
    parts.push(UiNode::KeyValue(facts));

    let resources: Vec<&Value> = status["resources"]
        .as_array()
        .into_iter()
        .flatten()
        .collect();
    let differ = resources
        .iter()
        .filter(|resource| resource["status"] != "Synced")
        .count();
    let rows = resources
        .iter()
        .map(|resource| {
            let kind = text(&resource["kind"]);
            let name = text(&resource["name"]);
            let namespace = text(&resource["namespace"]);
            let name_cell = match plurals.object(object, resource) {
                Some(object) => UiNode::ObjectLink { text: name, object },
                None => UiNode::text(name),
            };
            let synced = resource["status"].as_str().unwrap_or("Unknown");
            let health = resource["health"]["status"].as_str().unwrap_or("");
            vec![
                UiNode::text(kind),
                name_cell,
                UiNode::text(namespace),
                UiNode::status(sync_tone(synced), synced),
                match health {
                    "" => UiNode::text(""),
                    health => UiNode::status(health_tone(health), health),
                },
            ]
        })
        .collect::<Vec<_>>();
    let summary = match (resources.len(), differ) {
        (0, _) => "Argo CD hasn't reported any resources yet.".to_string(),
        (all, 0) => format!("All {all} resources match Git."),
        (all, differ) => format!("{differ} of {all} resources differ from Git."),
    };
    let mut resources_part = vec![UiNode::note(summary)];
    if !rows.is_empty() {
        resources_part.push(UiNode::Table {
            columns: ["Kind", "Name", "Namespace", "Sync", "Health"]
                .map(String::from)
                .to_vec(),
            rows,
        });
    }
    parts.push(UiNode::section("Resources", resources_part));

    let prune = automated["prune"].as_bool().unwrap_or(false);
    let question = match differ {
        0 => format!("Sync {}? Everything already matches Git.", object.name),
        1 => format!("Sync {}? 1 resource differs from Git.", object.name),
        differ => format!("Sync {}? {differ} resources differ from Git.", object.name),
    };
    let busy = busy(application).is_some();
    let mut buttons = vec![];
    if !busy {
        buttons.push(Button::new("Sync", "sync").primary().confirm(question));
    }
    buttons.push(Button::new("Refresh", "refresh"));
    buttons.push(Button::new("Hard refresh", "hard-refresh"));
    let mut fields = vec![];
    if !multi {
        fields.push(Field {
            id: "revision".into(),
            label: "Revision".into(),
            kind: FieldKind::Text {
                value: String::new(),
                placeholder: target_revision.into(),
            },
        });
    }
    let mut sync_part = vec![];
    if multi {
        sync_part.push(UiNode::note(
            "Each source syncs to its own target revision.",
        ));
    }
    fields.extend([
        Field {
            id: "prune".into(),
            label: "Prune resources Git no longer has".into(),
            kind: FieldKind::Checkbox { value: prune },
        },
        Field {
            id: "dryRun".into(),
            label: "Dry run".into(),
            kind: FieldKind::Checkbox { value: false },
        },
    ]);
    sync_part.push(UiNode::Form { fields, buttons });
    parts.push(UiNode::section("Sync", sync_part));

    let history: Vec<&Value> = status["history"].as_array().into_iter().flatten().collect();
    if !history.is_empty() {
        let rows = history
            .iter()
            .rev()
            .take(HISTORY)
            .map(|entry| {
                let revision = entry["revision"]
                    .as_str()
                    .or(entry["revisions"][0].as_str())
                    .unwrap_or_default();
                vec![
                    UiNode::text(text(&entry["id"])),
                    UiNode::text(short(revision)),
                    UiNode::text(text(&entry["deployedAt"])),
                ]
            })
            .collect();
        parts.push(UiNode::section(
            "History",
            vec![UiNode::Table {
                columns: ["ID", "Revision", "Deployed"].map(String::from).to_vec(),
                rows,
            }],
        ));
    }

    if let Some(url) = config["url"].as_str() {
        let url = format!(
            "{}/applications/{}/{}",
            url.trim_end_matches('/'),
            object.namespace,
            object.name
        );
        parts.push(UiNode::Url {
            text: "Open in Argo CD".into(),
            url,
        });
    }
    UiNode::Stack(parts)
}

/// How many of the resources a running sync has dealt with, of those it knows about so far.
fn progress(operation: &Value) -> Option<(usize, usize)> {
    let resources = operation["syncResult"]["resources"].as_array()?;
    let done = resources
        .iter()
        .filter(|resource| {
            let hook = resource["hookPhase"].as_str().unwrap_or_default();
            !resource["status"].is_null() && !matches!(hook, "Running" | "Pending")
        })
        .count();
    Some((done, resources.len()))
}

/// A commit hash as people quote it.
fn short(revision: &str) -> String {
    let hash = revision.len() == 40 && revision.bytes().all(|byte| byte.is_ascii_hexdigit());
    match hash {
        true => revision[..7].to_string(),
        false => revision.to_string(),
    }
}

/// What the cluster calls each kind in the URLs objects are reached at, which Argo CD's list of
/// resources leaves out. Learned from discovery, one request per group and version.
#[derive(Default)]
struct Plurals(BTreeMap<(String, String), BTreeMap<String, (String, bool)>>);

impl Plurals {
    fn discover(host: &dyn Host, object: &ObjectRef, application: &Value) -> Self {
        let wanted: BTreeSet<(String, String)> = application["status"]["resources"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|resource| (text(&resource["group"]), text(&resource["version"])))
            .collect();
        let mut plurals = Self::default();
        for (group, version) in wanted {
            let path = match group.as_str() {
                "" => format!("/api/{version}"),
                group => format!("/apis/{group}/{version}"),
            };
            // A kind this cluster doesn't serve is listed without a link.
            let Ok(list) = host.get(&object.context, &path) else {
                continue;
            };
            let kinds = list["resources"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|resource| !text(&resource["name"]).contains('/'))
                .map(|resource| {
                    let namespaced = resource["namespaced"].as_bool().unwrap_or(true);
                    (
                        text(&resource["kind"]),
                        (text(&resource["name"]), namespaced),
                    )
                })
                .collect();
            plurals.0.insert((group, version), kinds);
        }
        plurals
    }

    /// The resource as an object to link to, when it is in the cluster the Application is in.
    fn object(&self, application: &ObjectRef, resource: &Value) -> Option<ObjectRef> {
        let (group, version) = (text(&resource["group"]), text(&resource["version"]));
        let kind = text(&resource["kind"]);
        let (plural, namespaced) = self.0.get(&(group.clone(), version.clone()))?.get(&kind)?;
        Some(ObjectRef {
            context: application.context.clone(),
            kind: KindId::new(&group, &version, plural),
            kind_name: kind.as_str().into(),
            namespace: match namespaced {
                true => text(&resource["namespace"]).as_str().into(),
                false => "".into(),
            },
            name: text(&resource["name"]).as_str().into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use kubeslop_extension::{KubeRequest, Level, Method};

    use super::*;

    /// A cluster with one Application, which writes down every change asked of it.
    struct Fake {
        application: Value,
        patches: Mutex<Vec<(String, Value)>>,
    }

    impl Fake {
        fn new() -> Self {
            Self {
                application: json!({
                    "metadata": { "name": "shop", "namespace": "argocd" },
                    "spec": {
                        "project": "default",
                        "source": { "repoURL": "https://github.com/example/shop", "path": "deploy", "targetRevision": "main" },
                        "destination": { "server": "https://kubernetes.default.svc", "namespace": "shop" },
                        "syncPolicy": { "syncOptions": ["CreateNamespace=true"] }
                    },
                    "status": {
                        "sync": { "status": "OutOfSync", "revision": "0123456789abcdef0123456789abcdef01234567" },
                        "health": { "status": "Healthy" },
                        "resources": [
                            { "group": "apps", "version": "v1", "kind": "Deployment", "namespace": "shop", "name": "web", "status": "OutOfSync", "health": { "status": "Healthy" } },
                            { "group": "", "version": "v1", "kind": "Service", "namespace": "shop", "name": "web", "status": "Synced" },
                            { "group": "example.com", "version": "v1", "kind": "Widget", "namespace": "shop", "name": "w", "status": "Synced" }
                        ],
                        "history": [{ "id": 1, "revision": "abc", "deployedAt": "2026-12-01T10:00:00Z" }]
                    }
                }),
                patches: Mutex::default(),
            }
        }

        fn object() -> ObjectRef {
            ObjectRef {
                context: "kind".into(),
                kind: KindId::new(GROUP, "v1alpha1", APPLICATIONS),
                kind_name: "Application".into(),
                namespace: "argocd".into(),
                name: "shop".into(),
            }
        }

        fn target() -> Target {
            Target {
                context: "kind".into(),
                object: Some(Self::object()),
            }
        }
    }

    impl Host for Fake {
        fn kubernetes(&self, request: KubeRequest) -> Result<Value, Error> {
            match (request.method, request.path.as_str()) {
                (Method::Get, "/apis/argoproj.io/v1alpha1/namespaces/argocd/applications/shop") => {
                    Ok(self.application.clone())
                }
                (Method::Get, "/apis/apps/v1") => Ok(json!({ "resources": [
                    { "name": "deployments", "kind": "Deployment", "namespaced": true },
                    { "name": "deployments/scale", "kind": "Scale", "namespaced": true }
                ]})),
                (Method::Get, "/api/v1") => Ok(json!({ "resources": [
                    { "name": "services", "kind": "Service", "namespaced": true }
                ]})),
                (Method::Patch, path) => {
                    let body = request.body.unwrap_or_default();
                    self.patches.lock().unwrap().push((path.into(), body));
                    Ok(json!({}))
                }
                _ => Err(Error::new(ErrorKind::NotFound, request.path)),
            }
        }

        fn config(&self) -> Value {
            json!({ "url": "https://argocd.example.com/" })
        }

        fn log(&self, _: Level, _: &str) {}

        fn cluster(&self) -> kubeslop_extension::ClusterInfo {
            kubeslop_extension::ClusterInfo {
                context: "kind".into(),
                kubeconfig_names: Vec::new(),
                in_cluster: false,
            }
        }

        fn fetch(
            &self,
            _: kubeslop_extension::HttpRequest,
        ) -> Result<kubeslop_extension::HttpResponse, Error> {
            Err(Error::new(
                ErrorKind::Forbidden,
                "Argo CD reaches only the cluster",
            ))
        }
    }

    fn find<'a>(node: &'a UiNode, wanted: &mut impl FnMut(&UiNode) -> bool) -> Option<&'a UiNode> {
        if wanted(node) {
            return Some(node);
        }
        let children: Vec<&UiNode> = match node {
            UiNode::Stack(children)
            | UiNode::Columns(children)
            | UiNode::Section { children, .. } => children.iter().collect(),
            UiNode::KeyValue(pairs) => pairs.iter().map(|(_, value)| value).collect(),
            UiNode::Table { rows, .. } => rows.iter().flatten().collect(),
            _ => Vec::new(),
        };
        children.into_iter().find_map(|child| find(child, wanted))
    }

    #[test]
    fn the_sync_tab_says_what_differs_and_links_what_it_can() {
        let fake = Fake::new();
        let view = ArgoCd
            .render(&fake, &Fake::target(), "sync", &Value::Null)
            .unwrap();
        assert!(
            find(&view, &mut |node| *node
                == UiNode::status(Tone::Warning, "OutOfSync"))
            .is_some()
        );
        assert!(
            find(&view, &mut |node| *node
                == UiNode::note("1 of 3 resources differ from Git."))
            .is_some()
        );
        let link = find(
            &view,
            &mut |node| matches!(node, UiNode::ObjectLink { object, .. } if object.kind.is("apps", "deployments")),
        );
        let Some(UiNode::ObjectLink { object, .. }) = link else {
            panic!("the Deployment has no link: {view:#?}");
        };
        assert_eq!(&*object.namespace, "shop");
        // A kind the cluster doesn't serve has its name, without a link.
        assert!(find(&view, &mut |node| *node == UiNode::text("w")).is_some());
        assert!(find(&view, &mut |node| *node == UiNode::text("0123456")).is_some());
        assert!(find(&view, &mut |node| matches!(node, UiNode::Url { url, .. } if url == "https://argocd.example.com/applications/argocd/shop")).is_some());
        let buttons = view.buttons();
        assert_eq!(buttons[0].action, "sync");
        assert_eq!(
            buttons[0].confirm.as_deref(),
            Some("Sync shop? 1 resource differs from Git.")
        );
    }

    #[test]
    fn syncing_writes_the_operation_argo_cd_runs() {
        let fake = Fake::new();
        let input = json!({ "prune": true, "dryRun": false, "revision": " " });
        let result = ArgoCd
            .invoke(&fake, &Fake::target(), "sync", &input)
            .unwrap();
        assert_eq!(result.tone, Tone::Good);
        let patches = fake.patches.lock().unwrap();
        let (path, patch) = &patches[0];
        assert!(path.ends_with("/applications/shop"));
        let sync = &patch["operation"]["sync"];
        assert_eq!(sync["revision"], "main");
        assert_eq!(sync["prune"], true);
        assert_eq!(sync["syncOptions"], json!(["CreateNamespace=true"]));
    }

    #[test]
    fn a_running_sync_is_left_to_finish() {
        let mut fake = Fake::new();
        fake.application["status"]["operationState"] = json!({ "phase": "Running" });
        let error = ArgoCd
            .invoke(&fake, &Fake::target(), "sync", &json!({}))
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Conflict);
        let view = ArgoCd
            .render(&fake, &Fake::target(), "sync", &Value::Null)
            .unwrap();
        assert!(view.buttons().iter().all(|button| button.action != "sync"));
    }

    #[test]
    fn sync_is_offered_beside_refresh() {
        let actions: Vec<String> = ArgoCd
            .info()
            .contributions
            .into_iter()
            .filter_map(|contribution| match contribution {
                Contribution::Action(action) => Some(action.action),
                _ => None,
            })
            .collect();
        assert_eq!(actions, ["sync", "refresh"]);
    }

    #[test]
    fn the_sync_action_is_a_plain_sync() {
        let fake = Fake::new();
        // An action from the object's menu has no form, so no input.
        let result = ArgoCd
            .invoke(&fake, &Fake::target(), "sync", &Value::Null)
            .unwrap();
        assert!(result.message.unwrap().starts_with("Started syncing shop"));
        let patches = fake.patches.lock().unwrap();
        let operation = &patches[0].1["operation"];
        assert_eq!(operation["initiatedBy"]["username"], "kubeslop");
        assert_eq!(operation["sync"]["revision"], "main");
        assert_eq!(operation["sync"]["prune"], false);
        assert_eq!(operation["sync"]["dryRun"], false);
        assert!(operation["sync"]["revisions"].is_null());
    }

    /// A pinned chart with its values from Git, as an app of apps' children often are.
    fn multi_source(fake: &mut Fake) {
        let spec = &mut fake.application["spec"];
        spec["source"] = Value::Null;
        spec["sources"] = json!([
            { "repoURL": "https://charts.keel.sh", "chart": "keel", "targetRevision": "1.2.3",
              "helm": { "valueFiles": ["$values/apps/infra/keel/values.yaml"] } },
            { "repoURL": "https://github.com/example/apps.git", "targetRevision": "main", "ref": "values" }
        ]);
        fake.application["status"]["sync"] = json!({
            "status": "OutOfSync",
            "revisions": ["1.2.3", "89abcdef0123456789abcdef0123456789abcdef"]
        });
    }

    #[test]
    fn each_source_syncs_to_its_own_target() {
        let mut fake = Fake::new();
        multi_source(&mut fake);
        let input = json!({ "revision": "ignored", "prune": false, "dryRun": false });
        ArgoCd
            .invoke(&fake, &Fake::target(), "sync", &input)
            .unwrap();
        let patches = fake.patches.lock().unwrap();
        let sync = &patches[0].1["operation"]["sync"];
        assert_eq!(sync["revisions"], json!(["1.2.3", "main"]));
        assert!(sync["revision"].is_null());
        assert_eq!(sync["syncOptions"], json!(["CreateNamespace=true"]));
    }

    #[test]
    fn the_sync_tab_lists_every_source_and_asks_for_no_revision() {
        let mut fake = Fake::new();
        multi_source(&mut fake);
        let view = ArgoCd
            .render(&fake, &Fake::target(), "sync", &Value::Null)
            .unwrap();
        assert!(
            find(&view, &mut |node| *node
                == UiNode::text(
                    "https://charts.keel.sh keel at 1.2.3, synced 1.2.3"
                ))
            .is_some(),
            "{view:#?}"
        );
        assert!(
            find(&view, &mut |node| *node
                == UiNode::text(
                    "https://github.com/example/apps.git at main, synced 89abcde"
                ))
            .is_some()
        );
        let form = find(&view, &mut |node| matches!(node, UiNode::Form { .. }));
        let Some(UiNode::Form { fields, .. }) = form else {
            panic!("no form: {view:#?}");
        };
        assert!(fields.iter().all(|field| field.id != "revision"));
    }

    #[test]
    fn a_running_sync_shows_how_far_it_has_got() {
        let mut fake = Fake::new();
        fake.application["status"]["operationState"] = json!({
            "phase": "Running",
            "message": "waiting for healthy state of apps/Deployment/web",
            "syncResult": { "resources": [
                { "kind": "Service", "name": "web", "status": "Synced" },
                { "kind": "Deployment", "name": "web", "status": "Synced" },
                { "kind": "Job", "name": "migrate", "status": "Synced", "hookPhase": "Running" }
            ]}
        });
        let view = ArgoCd
            .render(&fake, &Fake::target(), "sync", &Value::Null)
            .unwrap();
        let banner = UiNode::Banner {
            tone: Tone::Neutral,
            text:
                "Syncing: 2 of 3 resources done. waiting for healthy state of apps/Deployment/web"
                    .into(),
        };
        assert!(
            find(&view, &mut |node| *node == banner).is_some(),
            "{view:#?}"
        );
    }

    #[test]
    fn a_sync_asked_for_but_not_started_is_not_asked_for_again() {
        let mut fake = Fake::new();
        fake.application["operation"] = json!({ "sync": { "revision": "main" } });
        let error = ArgoCd
            .invoke(&fake, &Fake::target(), "sync", &Value::Null)
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Conflict);
        assert!(fake.patches.lock().unwrap().is_empty());
        let view = ArgoCd
            .render(&fake, &Fake::target(), "sync", &Value::Null)
            .unwrap();
        assert!(view.buttons().iter().all(|button| button.action != "sync"));
    }

    #[test]
    fn the_last_sync_says_how_it_went_and_who_asked() {
        let mut fake = Fake::new();
        fake.application["status"]["operationState"] = json!({
            "phase": "Succeeded",
            "finishedAt": "2026-12-01T10:00:00Z",
            "operation": { "initiatedBy": { "username": "kubeslop" } }
        });
        let view = ArgoCd
            .render(&fake, &Fake::target(), "sync", &Value::Null)
            .unwrap();
        assert!(
            find(&view, &mut |node| *node
                == UiNode::status(Tone::Good, "Succeeded"))
            .is_some()
        );
        assert!(
            find(&view, &mut |node| *node
                == UiNode::text("2026-12-01T10:00:00Z by kubeslop"))
            .is_some()
        );
    }

    #[test]
    fn refreshing_sets_the_annotation() {
        let fake = Fake::new();
        ArgoCd
            .invoke(&fake, &Fake::target(), "hard-refresh", &Value::Null)
            .unwrap();
        let patches = fake.patches.lock().unwrap();
        assert_eq!(patches[0].1["metadata"]["annotations"][REFRESH], "hard");
    }
}
