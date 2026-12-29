//! Argo CD Applications: whether they match Git, what they made, and syncing them.
//!
//! Everything goes through the Kubernetes API as the person looking, never through Argo CD's own
//! server: an Application is a custom resource, a sync is a patch to its `operation` field and a
//! refresh is an annotation, so the cluster's RBAC decides who may do which.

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
                if phase(&application) == Some("Running") {
                    return Err(Error::new(
                        ErrorKind::Conflict,
                        "A sync is already running. Wait for it to finish, or terminate it in Argo CD.",
                    ));
                }
                let patch = sync_patch(&application, input);
                host.merge_patch(
                    &object.context,
                    &kubeslop_extension::object_path(object),
                    patch,
                )?;
                let dry = input["dryRun"].as_bool().unwrap_or(false);
                let message = match dry {
                    true => format!("Started a dry run of {}", object.name),
                    false => format!("Started syncing {}", object.name),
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

/// The operation Argo CD's controller picks up and runs, as `argocd app sync` writes it.
fn sync_patch(application: &Value, input: &Value) -> Value {
    let spec = &application["spec"];
    let typed = input["revision"]
        .as_str()
        .map(str::trim)
        .unwrap_or_default();
    let revision = match typed {
        "" => source(spec)["targetRevision"].as_str().unwrap_or("HEAD"),
        typed => typed,
    };
    let mut sync = json!({
        "revision": revision,
        "prune": input["prune"].as_bool().unwrap_or(false),
        "dryRun": input["dryRun"].as_bool().unwrap_or(false),
    });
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

fn phase(application: &Value) -> Option<&str> {
    application["status"]["operationState"]["phase"].as_str()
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
        let said = match message.as_str() {
            "" => format!("Last operation: {phase}"),
            message => format!("Last operation: {phase}. {message}"),
        };
        if tone == Tone::Error || phase == "Running" {
            parts.push(UiNode::Banner { tone, text: said });
        }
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

    let source = source(spec);
    let mut facts = vec![("Repository".into(), UiNode::text(text(&source["repoURL"])))];
    for (label, field) in [("Path", "path"), ("Chart", "chart")] {
        if let Some(value) = source[field].as_str() {
            facts.push((label.into(), UiNode::text(value)));
        }
    }
    let target_revision = source["targetRevision"].as_str().unwrap_or("HEAD");
    facts.push(("Target".into(), UiNode::text(target_revision)));
    if let Some(revision) = status["sync"]["revision"].as_str() {
        facts.push(("Synced revision".into(), UiNode::text(short(revision))));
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
    if let Some(finished) = operation["finishedAt"].as_str() {
        facts.push(("Last synced".into(), UiNode::text(finished)));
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
    let busy = phase(application) == Some("Running");
    let mut buttons = vec![];
    if !busy {
        buttons.push(Button::new("Sync", "sync").primary().confirm(question));
    }
    buttons.push(Button::new("Refresh", "refresh"));
    buttons.push(Button::new("Hard refresh", "hard-refresh"));
    parts.push(UiNode::section(
        "Sync",
        vec![UiNode::Form {
            fields: vec![
                Field {
                    id: "revision".into(),
                    label: "Revision".into(),
                    kind: FieldKind::Text {
                        value: String::new(),
                        placeholder: target_revision.into(),
                    },
                },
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
            ],
            buttons,
        }],
    ));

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
            Err(Error::new(ErrorKind::Forbidden, "Argo CD reaches only the cluster"))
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
    fn refreshing_sets_the_annotation() {
        let fake = Fake::new();
        ArgoCd
            .invoke(&fake, &Fake::target(), "hard-refresh", &Value::Null)
            .unwrap();
        let patches = fake.patches.lock().unwrap();
        assert_eq!(patches[0].1["metadata"]["annotations"][REFRESH], "hard");
    }
}
