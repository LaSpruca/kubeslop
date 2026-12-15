//! Writes to a kubeconfig of its own while the backend is using it.

#![allow(clippy::unwrap_used)]

use std::{
    fs,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    extract::{Request as HttpRequest, State},
    http::{StatusCode, header::AUTHORIZATION},
    response::{IntoResponse as _, Response as HttpResponse},
};
use futures::StreamExt as _;
use serde_json::json;
use services::KubeServices;
use services_api::{
    Connection, ContextId, Event, EventStream, KindId, Request, ResourceQuery, Response, Services,
    Topic,
};
use tokio::{net::TcpListener, runtime::Handle, time::timeout};

const PATIENCE: Duration = Duration::from_secs(20);

struct Server {
    token: &'static str,
    /// What its only pod is called.
    pod: &'static str,
    version_checks: AtomicUsize,
}

/// Enough of an API server to connect to and to list pods from, for one token.
async fn answer(State(server): State<Arc<Server>>, request: HttpRequest) -> HttpResponse {
    let expected = format!("Bearer {}", server.token);
    if request
        .headers()
        .get(AUTHORIZATION)
        .map(|sent| sent.as_bytes())
        != Some(expected.as_bytes())
    {
        let status = json!({
            "kind": "Status", "apiVersion": "v1", "status": "Failure",
            "message": "Unauthorized", "reason": "Unauthorized", "code": 401,
        });
        return (StatusCode::UNAUTHORIZED, Json(status)).into_response();
    }
    let watching = request
        .uri()
        .query()
        .is_some_and(|query| query.contains("watch=true"));
    let body = match request.uri().path() {
        "/version" => {
            server.version_checks.fetch_add(1, Ordering::SeqCst);
            json!({
                "major": "1", "minor": "35", "gitVersion": "v1.35.0", "gitCommit": "",
                "gitTreeState": "", "buildDate": "", "goVersion": "", "compiler": "",
                "platform": "",
            })
        }
        "/api" => {
            json!({"kind": "APIVersions", "versions": ["v1"], "serverAddressByClientCIDRs": []})
        }
        "/apis" => json!({"kind": "APIGroupList", "apiVersion": "v1", "groups": []}),
        "/api/v1" => json!({
            "kind": "APIResourceList", "groupVersion": "v1",
            "resources": [{
                "name": "pods", "singularName": "pod", "namespaced": true, "kind": "Pod",
                "verbs": ["get", "list", "watch"],
            }],
        }),
        "/api/v1/pods" if watching => futures::future::pending().await,
        "/api/v1/pods" => json!({
            "kind": "PodList", "apiVersion": "v1", "metadata": {"resourceVersion": "1"},
            "items": [{"metadata": {"name": server.pod, "namespace": "shop", "uid": server.pod}}],
        }),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    Json(body).into_response()
}

async fn serve(token: &'static str, pod: &'static str) -> (String, Arc<Server>) {
    let server = Arc::new(Server {
        token,
        pod,
        version_checks: AtomicUsize::new(0),
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let router = Router::new().fallback(answer).with_state(server.clone());
    tokio::spawn(async move { axum::serve(listener, router).await });
    (address, server)
}

/// A folder that goes away with the test.
struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("kubeslop-{name}-{}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).ok();
    }
}

/// One cluster and user for each context, all named alike.
fn kubeconfig(current: &str, contexts: &[(&str, &str, &str)]) -> String {
    let named = |entry: &dyn Fn(&(&str, &str, &str)) -> serde_json::Value| {
        contexts.iter().map(entry).collect::<Vec<_>>()
    };
    json!({
        "apiVersion": "v1", "kind": "Config", "current-context": current,
        "clusters": named(&|(name, server, _)| json!({"name": name, "cluster": {"server": server}})),
        "users": named(&|(name, _, token)| json!({"name": name, "user": {"token": token}})),
        "contexts": named(&|(name, ..)| json!({"name": name, "context": {"cluster": name, "user": name}})),
    })
    .to_string()
}

async fn contexts(services: &KubeServices) -> Vec<String> {
    match services.request(Request::ListContexts).await {
        Ok(Response::Contexts(contexts)) => {
            contexts.iter().map(|info| info.id.to_string()).collect()
        }
        other => panic!("{other:?}"),
    }
}

async fn wait<T>(stream: &mut EventStream, mut found: impl FnMut(Event) -> Option<T>) -> T {
    let search = async {
        while let Some(event) = stream.next().await {
            if let Some(found) = found(event) {
                return found;
            }
        }
        panic!("the stream ended");
    };
    timeout(PATIENCE, search)
        .await
        .expect("nothing matched in time")
}

fn connected(event: Event) -> Option<()> {
    matches!(event, Event::Connection(Connection::Connected { .. })).then_some(())
}

fn refused(event: Event) -> Option<()> {
    matches!(event, Event::Connection(Connection::Error(_))).then_some(())
}

fn connection(services: &KubeServices, context: &str) -> EventStream {
    services.subscribe(Topic::Connection {
        context: ContextId::from(context),
    })
}

fn pods(services: &KubeServices, context: &str) -> EventStream {
    let pods = KindId::new("", "v1", "pods");
    services.subscribe(Topic::Resources(ResourceQuery::all(context.into(), pods)))
}

async fn pod_called(stream: &mut EventStream, name: &str) {
    wait(stream, |event| match event {
        Event::Snapshot { rows, .. } => rows.iter().any(|row| &*row.uid == name).then_some(()),
        _ => None,
    })
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn what_is_open_moves_to_new_credentials_and_servers() {
    let folder = Folder::new("moves");
    let path = folder.file("config");
    let (first, _) = serve("fresh", "first").await;
    let (second, _) = serve("fresh", "second").await;
    fs::write(&path, kubeconfig("shop", &[("shop", &first, "expired")])).unwrap();

    let services = KubeServices::from_kubeconfig(vec![path.clone()], Handle::current());
    let mut changes = services.kubeconfig_changes();
    let mut connection = connection(&services, "shop");
    let mut pods = pods(&services, "shop");
    wait(&mut connection, refused).await;

    fs::write(&path, kubeconfig("shop", &[("shop", &first, "fresh")])).unwrap();
    timeout(PATIENCE, changes.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    wait(&mut connection, connected).await;
    pod_called(&mut pods, "first").await;

    // Many tools write a new file and move it into place.
    let written = folder.file("config.new");
    fs::write(&written, kubeconfig("shop", &[("shop", &second, "fresh")])).unwrap();
    fs::rename(&written, &path).unwrap();
    timeout(PATIENCE, changes.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    wait(&mut connection, connected).await;
    pod_called(&mut pods, "second").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn other_changes_leave_connections_alone() {
    let folder = Folder::new("alone");
    let path = folder.file("config");
    let (address, server) = serve("fresh", "first").await;
    let shop = ("shop", address.as_str(), "fresh");
    fs::write(&path, kubeconfig("shop", &[shop])).unwrap();

    let services = KubeServices::from_kubeconfig(vec![path.clone()], Handle::current());
    let mut changes = services.kubeconfig_changes();
    let mut connection = connection(&services, "shop");
    wait(&mut connection, connected).await;

    let other = ("other", "http://127.0.0.1:9", "unused");
    fs::write(&path, kubeconfig("other", &[other, shop])).unwrap();
    timeout(PATIENCE, changes.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(contexts(&services).await, ["other", "shop"]);
    assert!(
        timeout(Duration::from_secs(1), connection.next())
            .await
            .is_err(),
        "the connection was disturbed"
    );
    assert_eq!(server.version_checks.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_broken_file_keeps_its_contexts_and_a_new_one_is_noticed() {
    let folder = Folder::new("broken");
    let (path, later) = (folder.file("config"), folder.file("later"));
    let server = "http://127.0.0.1:9";
    fs::write(&path, kubeconfig("shop", &[("shop", server, "")])).unwrap();

    let files = vec![path.clone(), later.clone()];
    let services = KubeServices::from_kubeconfig(files, Handle::current());
    let mut changes = services.kubeconfig_changes();
    assert_eq!(contexts(&services).await, ["shop"]);

    fs::write(&later, kubeconfig("later", &[("later", server, "")])).unwrap();
    timeout(PATIENCE, changes.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(contexts(&services).await, ["shop", "later"]);

    fs::write(&path, "contexts: [{").unwrap();
    let read = timeout(PATIENCE, changes.next()).await.unwrap().unwrap();
    assert!(read.unwrap_err().message.contains("config"));
    assert_eq!(contexts(&services).await, ["shop", "later"]);

    fs::write(&path, kubeconfig("shop", &[("renamed", server, "")])).unwrap();
    timeout(PATIENCE, changes.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(contexts(&services).await, ["renamed", "later"]);
}
