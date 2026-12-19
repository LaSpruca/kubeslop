//! Runs against a real cluster, so it is ignored unless asked for:
//!
//! ```sh
//! KUBESLOP_TEST_KUBECONFIG=… cargo test -p services --test cluster -- --ignored
//! ```
//!
//! It creates and deletes objects, and therefore only accepts a context called `kubeslop-test`
//! that has been given `tests/fixture.yaml`.

#![allow(clippy::unwrap_used)]

use std::{collections::HashMap, sync::Arc, time::Duration};

use futures::StreamExt as _;
use services::KubeServices;
use services_api::{
    Connection, ContextId, ErrorKind, Event, EventStream, KindId, LogQuery, ObjectDetail,
    ObjectRef, Request, ResourceQuery, Response, Row, ServiceError, Services, Tone, Topic,
};
use tokio::{runtime::Handle, time::timeout};

const CONTEXT: &str = "kubeslop-test";
const PATIENCE: Duration = Duration::from_secs(120);

async fn services() -> KubeServices {
    let path = std::env::var_os("KUBESLOP_TEST_KUBECONFIG").expect("KUBESLOP_TEST_KUBECONFIG");
    let services = KubeServices::from_kubeconfig(vec![path.into()], Handle::current());
    let Ok(Response::Contexts(contexts)) = services.request(Request::ListContexts).await else {
        panic!("no contexts");
    };
    assert!(
        contexts.len() == 1 && contexts[0].id == ContextId::from(CONTEXT),
        "refusing to run against anything but {CONTEXT}"
    );
    services
}

fn kind(group: &str, plural: &str) -> KindId {
    KindId::new(group, "v1", plural)
}

fn object(group: &str, plural: &str, kind_name: &str, name: &str) -> ObjectRef {
    ObjectRef {
        context: CONTEXT.into(),
        kind: kind(group, plural),
        kind_name: kind_name.into(),
        namespace: "shop".into(),
        name: name.into(),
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

struct Table {
    stream: EventStream,
    rows: HashMap<String, Arc<Row>>,
}

impl Table {
    fn open(services: &KubeServices, kind: KindId, labels: Option<&str>) -> Self {
        Self::open_in(services, kind, Some("shop"), labels)
    }

    /// `namespace` is `None` for every namespace, and for kinds that have none.
    fn open_in(
        services: &KubeServices,
        kind: KindId,
        namespace: Option<&str>,
        labels: Option<&str>,
    ) -> Self {
        let stream = services.subscribe(Topic::Resources(ResourceQuery {
            context: CONTEXT.into(),
            kind,
            namespace: namespace.map(String::from),
            labels: labels.map(String::from),
            fields: None,
        }));
        Self {
            stream,
            rows: HashMap::new(),
        }
    }

    async fn until(&mut self, done: impl Fn(&[&Row]) -> bool) {
        let rows = &mut self.rows;
        if done(&rows.values().map(|row| &**row).collect::<Vec<_>>()) {
            return;
        }
        wait(&mut self.stream, |event| {
            match event {
                Event::Snapshot { rows: all, .. } => {
                    *rows = all
                        .into_iter()
                        .map(|row| (row.uid.to_string(), row))
                        .collect();
                }
                Event::Changes { upserted, removed } => {
                    rows.extend(upserted.into_iter().map(|row| (row.uid.to_string(), row)));
                    removed.iter().for_each(|uid| drop(rows.remove(uid)));
                }
                Event::Failed(error) => panic!("{error:?}"),
                _ => {}
            }
            done(&rows.values().map(|row| &**row).collect::<Vec<_>>()).then_some(())
        })
        .await
    }
}

async fn get(
    services: &KubeServices,
    object: &ObjectRef,
) -> Result<Box<ObjectDetail>, ServiceError> {
    match services
        .request(Request::GetObject {
            object: object.clone(),
        })
        .await?
    {
        Response::Object(detail) => Ok(detail),
        other => panic!("{other:?}"),
    }
}

async fn apply(
    services: &KubeServices,
    object: &ObjectRef,
    manifest: &str,
    resource_version: &str,
    dry_run: bool,
) -> Result<Box<ObjectDetail>, ServiceError> {
    let request = Request::Apply {
        object: object.clone(),
        manifest: manifest.into(),
        resource_version: resource_version.into(),
        dry_run,
    };
    match services.request(request).await? {
        Response::Applied(detail) => Ok(detail),
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a throwaway cluster"]
async fn works_against_a_real_cluster() {
    let services = services().await;
    let context = ContextId::from(CONTEXT);

    let mut connection = services.subscribe(Topic::Connection {
        context: context.clone(),
    });
    let version = wait(&mut connection, |event| match event {
        Event::Connection(Connection::Connected { version, .. }) => Some(version),
        _ => None,
    });
    assert!(version.await.starts_with("v1."));

    let discover = Request::Discover {
        context: context.clone(),
    };
    let Ok(Response::Kinds(kinds)) = services.request(discover).await else {
        panic!()
    };
    let basket = kinds
        .iter()
        .find(|kind| &*kind.name == "Basket")
        .expect("custom kinds are found");
    assert!(basket.custom && basket.namespaced);
    assert!(
        kinds
            .iter()
            .any(|kind| &*kind.name == "Node" && !kind.namespaced && !kind.custom)
    );
    assert_eq!(
        kinds.iter().filter(|kind| &*kind.name == "Event").count(),
        1
    );

    // Custom kinds bring their own columns, without the age that every table has.
    let mut baskets = services.subscribe(Topic::Resources(ResourceQuery {
        context: context.clone(),
        kind: basket.id.clone(),
        namespace: None,
        labels: None,
        fields: None,
    }));
    let columns = wait(&mut baskets, |event| match event {
        Event::Snapshot { columns, .. } => Some(columns),
        _ => None,
    });
    let names: Vec<_> = columns
        .await
        .iter()
        .map(|column| column.name.to_string())
        .collect();
    assert_eq!(names, ["Size"]);

    let web = object("apps", "deployments", "Deployment", "web");
    let mut pods = Table::open(&services, kind("", "pods"), Some("app=web"));
    let running = |rows: &[&Row], count| {
        rows.len() == count && rows.iter().all(|row| row.status.tone == Tone::Good)
    };
    pods.until(|rows| running(rows, 2)).await;

    // Scaling shows up in an open table without asking again.
    services
        .request(Request::Scale {
            object: web.clone(),
            replicas: 3,
        })
        .await
        .unwrap();
    pods.until(|rows| running(rows, 3)).await;
    services
        .request(Request::Scale {
            object: web.clone(),
            replicas: 2,
        })
        .await
        .unwrap();
    pods.until(|rows| running(rows, 2)).await;

    // A dry run changes nothing, and an edit of an old version is refused.
    let before = get(&services, &web).await.unwrap();
    assert_eq!(before.pod_selector.as_deref(), Some("app=web"));
    let edited = before
        .manifest
        .replace("example.com/team: shop", "example.com/team: checkout");
    assert_ne!(edited, before.manifest);
    let mut current = before.clone();
    for attempt in 0.. {
        // Its status keeps moving for a moment after scaling.
        current = get(&services, &web).await.unwrap();
        match apply(&services, &web, &edited, &current.resource_version, true).await {
            Ok(checked) => {
                assert!(checked.manifest.contains("team: checkout"));
                break;
            }
            Err(error) => assert!(
                error.kind == ErrorKind::Conflict && attempt < 10,
                "{error:?}"
            ),
        }
    }
    assert_eq!(
        get(&services, &web).await.unwrap().manifest,
        before.manifest
    );
    let saved = apply(&services, &web, &edited, &current.resource_version, false)
        .await
        .unwrap();
    assert!(saved.manifest.contains("team: checkout"));
    let stale = apply(
        &services,
        &web,
        &before.manifest,
        &current.resource_version,
        false,
    )
    .await;
    assert_eq!(stale.unwrap_err().kind, ErrorKind::Conflict);

    // The server's own validation reaches the editor.
    let current = get(&services, &web).await.unwrap();
    let wrong = current.manifest.replace("replicas: 2", "replicaz: 2");
    let refused = apply(&services, &web, &wrong, &current.resource_version, true)
        .await
        .unwrap_err();
    assert!(refused.message.contains("replicaz"), "{refused:?}");
    let back = current.manifest.replace("team: checkout", "team: shop");
    let version = get(&services, &web).await.unwrap().resource_version;
    apply(&services, &web, &back, &version, false)
        .await
        .unwrap();

    let schema = Request::Schema {
        context: context.clone(),
        kind: web.kind.clone(),
    };
    let Ok(Response::Schema(schema)) = services.request(schema).await else {
        panic!()
    };
    assert!(schema["$ref"].as_str().unwrap().ends_with("Deployment"));

    // Logs of every pod of the deployment.
    let query = LogQuery {
        object: web.clone(),
        container: None,
        previous: false,
        tail: 100,
    };
    let mut logs = services.subscribe(Topic::Logs(query));
    let mut seen = std::collections::HashSet::new();
    wait(&mut logs, |event| {
        if let Event::Logs(lines) = event {
            assert!(lines.iter().all(|line| line.time.is_some()));
            seen.extend(lines.into_iter().map(|line| line.pod));
        }
        (seen.len() >= 2).then_some(())
    })
    .await;
    drop(logs);

    // A shell with a terminal of the right size.
    pods.until(|rows| running(rows, 2)).await;
    let pod = pods.rows.values().next().unwrap().object.name.to_string();
    let session = "test".to_string();
    let mut shell = services.subscribe(Topic::Shell {
        session: session.clone(),
        context: context.clone(),
        namespace: "shop".into(),
        pod,
        container: None,
    });
    let size = Request::ShellResize {
        session: session.clone(),
        columns: 91,
        rows: 33,
    };
    services.request(size).await.unwrap();
    let data = b"sleep 1; echo size=$(stty size); exit\n".to_vec();
    services
        .request(Request::ShellInput {
            session: session.clone(),
            data,
        })
        .await
        .unwrap();
    let mut output = String::new();
    let exited = wait(&mut shell, |event| match event {
        Event::ShellOutput(data) => {
            output += &String::from_utf8_lossy(&data);
            None
        }
        Event::ShellExited(reason) => Some(reason),
        Event::Failed(error) => panic!("{error:?}"),
        _ => None,
    });
    assert_eq!(exited.await, None);
    assert!(output.contains("size=33 91"), "{output}");

    // Suspending and deleting are reported on an open object.
    let nightly = object("batch", "cronjobs", "CronJob", "nightly");
    let mut watched = services.subscribe(Topic::Object {
        object: nightly.clone(),
    });
    let suspended = |wanted| {
        move |event| match event {
            Event::Object(detail) if detail.suspended == Some(wanted) => Some(()),
            _ => None,
        }
    };
    wait(&mut watched, suspended(false)).await;
    let suspend = |suspended| Request::SetSuspended {
        object: nightly.clone(),
        suspended,
    };
    services.request(suspend(true)).await.unwrap();
    wait(&mut watched, suspended(true)).await;
    services.request(suspend(false)).await.unwrap();
    wait(&mut watched, suspended(false)).await;

    // Running it now makes a Job of its own, which the CronJob owns and which runs to the end.
    let triggered = Request::Trigger {
        object: nightly.clone(),
    };
    let Ok(Response::Applied(job)) = services.request(triggered).await else {
        panic!("no Job");
    };
    let job = job.row.object.clone();
    assert!(job.name.starts_with("nightly-manual-"), "{job:?}");
    let mut watched_job = services.subscribe(Topic::Object {
        object: job.clone(),
    });
    let done = wait(&mut watched_job, |event| match event {
        Event::Object(detail) if &*detail.row.status.text == "Complete" => Some(detail),
        _ => None,
    });
    assert_eq!(done.await.owners, std::slice::from_ref(&nightly));
    services
        .request(Request::Delete { object: job })
        .await
        .unwrap();

    let restarted = Request::Restart {
        object: web.clone(),
    };
    let old: Vec<_> = pods.rows.keys().cloned().collect();
    services.request(restarted).await.unwrap();
    pods.until(|rows| {
        running(rows, 2) && rows.iter().all(|row| !old.contains(&row.uid.to_string()))
    })
    .await;

    let mut metrics = services.subscribe(Topic::Metrics {
        object: web,
        range: 3600,
        prometheus: None,
    });
    let sample = wait(&mut metrics, |event| match event {
        Event::Metrics(snapshot) => snapshot.samples.last().copied().map(|s| (s, snapshot)),
        _ => None,
    });
    let (sample, snapshot) = sample.await;
    assert!(sample.memory > 0.);
    assert_eq!(snapshot.cpu_request, Some(0.02));
    assert_eq!(
        snapshot.cpu_limit, None,
        "one container without a limit means there is none"
    );

    let missing = object("", "pods", "Pod", "nope");
    assert_eq!(
        get(&services, &missing).await.unwrap_err().kind,
        ErrorKind::NotFound
    );
}

/// Pauses the cluster for a while, as closing a laptop would seem to do.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a throwaway cluster in a container called kubeslop-test"]
async fn catches_up_after_the_connection_was_lost() {
    let docker = |action: &str| {
        let done = std::process::Command::new("docker")
            .args([action, CONTEXT])
            .status();
        assert!(done.unwrap().success());
    };
    let services = services().await;
    let mut connection = services.subscribe(Topic::Connection {
        context: CONTEXT.into(),
    });
    let connected = |wanted: bool| {
        move |event| match event {
            Event::Connection(Connection::Connected { .. }) if wanted => Some(()),
            Event::Connection(Connection::Error(_)) if !wanted => Some(()),
            _ => None,
        }
    };
    wait(&mut connection, connected(true)).await;
    let mut pods = Table::open(&services, kind("", "pods"), Some("app=web"));
    pods.until(|rows| rows.len() == 2).await;

    docker("pause");
    wait(&mut connection, connected(false)).await;
    docker("unpause");
    wait(&mut connection, connected(true)).await;

    let web = object("apps", "deployments", "Deployment", "web");
    services
        .request(Request::Scale {
            object: web.clone(),
            replicas: 1,
        })
        .await
        .unwrap();
    pods.until(|rows| rows.len() == 1).await;
    services
        .request(Request::Scale {
            object: web,
            replicas: 2,
        })
        .await
        .unwrap();
    pods.until(|rows| rows.len() == 2).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a throwaway cluster"]
async fn forwards_a_service_port_to_this_computer() {
    use tokio::io::AsyncReadExt as _;

    let services = services().await;
    let mut pods = Table::open(&services, kind("", "pods"), Some("app=echo"));
    pods.until(|rows| rows.iter().any(|row| row.status.tone == Tone::Good))
        .await;

    let spec = services_api::PortForwardSpec {
        target: object("", "services", "Service", "echo"),
        port: 80,
        local_port: None,
        protocol: services_api::ForwardProtocol::Tcp,
    };
    let Ok(Response::PortForward(forward)) =
        services.request(Request::StartPortForward(spec)).await
    else {
        panic!("not started");
    };
    // The Service's port 80 is the containers' port called http.
    assert_eq!(forward.pod_port, 8080);
    assert!(forward.pod.starts_with("echo-"), "{}", forward.pod);

    let mut list = services.subscribe(Topic::PortForwards);
    let listed = wait(&mut list, |event| match event {
        Event::PortForwards(list) if !list.is_empty() => Some(list),
        _ => None,
    })
    .await;
    assert_eq!(listed[0].id, forward.id);

    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", forward.local_port))
        .await
        .unwrap();
    let mut answer = String::new();
    timeout(PATIENCE, stream.read_to_string(&mut answer))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(answer.trim(), "hello");

    services
        .request(Request::StopPortForward {
            id: forward.id.clone(),
        })
        .await
        .unwrap();
    wait(&mut list, |event| match event {
        Event::PortForwards(list) if list.is_empty() => Some(()),
        _ => None,
    })
    .await;
    // Nothing listens there any more.
    assert!(
        tokio::net::TcpStream::connect(("127.0.0.1", forward.local_port))
            .await
            .is_err()
    );
}

/// Reads a shell's output until `wanted` turns up, typing `typed` once it has started.
async fn shell_until(
    services: &KubeServices,
    shell: &mut EventStream,
    session: &str,
    typed: &str,
    wanted: &str,
) -> String {
    let mut output = String::new();
    let mut sent = false;
    loop {
        let event = wait(shell, Some).await;
        match event {
            Event::ShellOutput(data) => output += &String::from_utf8_lossy(&data),
            Event::ShellExited(reason) => panic!("the shell ended: {reason:?}\n{output}"),
            Event::Failed(error) => panic!("{error:?}"),
            _ => {}
        }
        // The prompt has turned up once the node's shell is talking.
        if !sent && output.contains('#') {
            let input = Request::ShellInput {
                session: session.into(),
                data: typed.as_bytes().to_vec(),
            };
            services.request(input).await.unwrap();
            sent = true;
        }
        if output.contains(wanted) {
            return output;
        }
    }
}

/// Opens shells on the cluster's node, and leaves no pod behind however they end.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a throwaway cluster"]
async fn opens_a_shell_on_a_node() {
    let services = services().await;
    let mut nodes = Table::open_in(&services, kind("", "nodes"), None, None);
    nodes.until(|rows| !rows.is_empty()).await;
    let node = nodes.rows.values().next().unwrap().object.name.to_string();
    let mut helpers = Table::open_in(
        &services,
        kind("", "pods"),
        Some("kube-system"),
        Some("app.kubernetes.io/name=node-shell"),
    );
    let open = |session: &str| {
        services.subscribe(Topic::NodeShell {
            session: session.into(),
            context: CONTEXT.into(),
            node: node.clone(),
            // The fixture's image, already on the node; busybox has nsenter.
            image: Some("rancher/mirrored-library-busybox:1.36.1".into()),
        })
    };

    // The shell is the node's: its host name, and its first process rather than the pod's.
    let mut shell = open("node-1");
    let typed = "echo \"$(hostname)/$(cat /proc/1/comm)\"; exit\r";
    let output = shell_until(&services, &mut shell, "node-1", typed, &format!("{node}/")).await;
    assert!(!output.contains(&format!("{node}/sleep")), "{output}");
    let ended = wait(&mut shell, |event| match event {
        Event::ShellExited(reason) => Some(reason),
        _ => None,
    });
    assert_eq!(ended.await, None);
    helpers.until(|rows| rows.is_empty()).await;

    // Closing it, as closing its tab does, removes the pod as well.
    let mut shell = open("node-2");
    shell_until(&services, &mut shell, "node-2", "echo ready\r", "ready\r\n").await;
    helpers.until(|rows| rows.len() == 1).await;
    drop(shell);
    helpers.until(|rows| rows.is_empty()).await;
}
