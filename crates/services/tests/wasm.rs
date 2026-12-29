//! A real extension, built to WebAssembly, run through the host.
#![cfg(feature = "wasm")]
#![allow(clippy::unwrap_used)]

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

use kubeslop_extension::{
    ClusterInfo, GOOGLE, Host, HttpRequest, HttpResponse, KubeRequest, Level, MetricsAnswer,
    MetricsRequest, Method, Target,
};
use serde_json::{Value, json};
use services::{
    Loaded,
    wasm::{Limits, WasmExtension, load_directory},
};
use services_api::{ErrorKind, KindId, ObjectRef, ServiceError, UiNode};

const MANIFEST: &str = include_str!("../../../extensions/argocd/kubeslop-extension.yaml");

fn component() -> Option<Vec<u8>> {
    built("argocd")
}

fn built(name: &str) -> Option<Vec<u8>> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join(format!("../../target/extensions/{name}.wasm"));
    std::fs::read(path).ok()
}

#[derive(Default)]
struct Fake {
    requests: Mutex<Vec<KubeRequest>>,
    fetched: Mutex<Vec<HttpRequest>>,
}

impl Host for Fake {
    fn kubernetes(&self, request: KubeRequest) -> Result<Value, ServiceError> {
        self.requests.lock().unwrap().push(request.clone());
        match (request.method, request.path.as_str()) {
            (Method::Get, "/apis/argoproj.io/v1alpha1/namespaces/argocd/applications/shop") => {
                Ok(json!({
                    "metadata": { "name": "shop", "namespace": "argocd" },
                    "spec": { "project": "default", "source": { "repoURL": "https://example.com/shop" } },
                    "status": { "sync": { "status": "Synced" }, "health": { "status": "Healthy" } }
                }))
            }
            (Method::Patch, _) => Ok(json!({})),
            _ => Err(ServiceError::new(ErrorKind::NotFound, "not here")),
        }
    }

    fn config(&self) -> Value {
        json!({ "url": "https://argocd.example.com" })
    }

    fn log(&self, _: Level, _: &str) {}

    fn cluster(&self) -> ClusterInfo {
        ClusterInfo {
            context: "gke_acme_us-west2_main".into(),
            kubeconfig_names: vec!["gke_acme_us-west2_main".into()],
            in_cluster: false,
        }
    }

    fn fetch(&self, request: HttpRequest) -> Result<HttpResponse, ServiceError> {
        self.fetched.lock().unwrap().push(request);
        Ok(HttpResponse {
            status: 200,
            headers: Vec::new(),
            body: r#"{"status":"success","data":{"resultType":"matrix","result":[]}}"#.into(),
        })
    }
}

fn target() -> Target {
    Target {
        context: "kind".into(),
        object: Some(ObjectRef {
            context: "kind".into(),
            kind: KindId::new("argoproj.io", "v1alpha1", "applications"),
            kind_name: "Application".into(),
            namespace: "argocd".into(),
            name: "shop".into(),
        }),
    }
}

#[test]
#[ignore = "needs script/build-extension argocd"]
fn the_argo_cd_component_draws_and_acts_through_the_host() {
    let bytes = component().expect("run script/build-extension argocd first");
    let extension = Arc::new(WasmExtension::load(&bytes, Limits::default()).unwrap());
    let loaded = Loaded::shared(extension.clone(), Value::Null);
    assert_eq!(loaded.info.id, "nz.laspruca.kubeslop.argocd");
    assert!(
        !loaded
            .info
            .object_tabs(&target().object.unwrap().kind)
            .collect::<Vec<_>>()
            .is_empty()
    );

    let host = Arc::new(Fake::default());
    let view = loaded
        .runnable
        .render(host.clone(), &target(), "sync", &Value::Null)
        .unwrap();
    let UiNode::Stack(parts) = view else {
        panic!("a stack of parts");
    };
    assert!(!parts.is_empty());

    let done = loaded
        .runnable
        .invoke(host.clone(), &target(), "refresh", &Value::Null)
        .unwrap();
    assert!(done.message.is_some());
    let synced = loaded
        .runnable
        .invoke(host.clone(), &target(), "sync", &Value::Null)
        .unwrap();
    assert!(synced.message.is_some());
    let requests = host.requests.lock().unwrap();
    assert!(
        requests
            .iter()
            .any(|request| request.method == Method::Patch)
    );
    assert!(requests.iter().any(|request| {
        request.method == Method::Patch
            && request.body.as_ref().is_some_and(|body| {
                body["operation"]["initiatedBy"]["username"] == "kubeslop"
            })
    }));

    // Errors come back as errors, not as traps.
    let unknown = loaded
        .runnable
        .render(host.clone(), &target(), "nothing", &Value::Null)
        .unwrap_err();
    assert_eq!(unknown.kind, ErrorKind::NotFound);
}

#[test]
#[ignore = "needs script/build-extension argocd"]
fn a_directory_of_packages_is_loaded_with_their_settings() {
    let bytes = component().expect("run script/build-extension argocd first");
    let directory = tempfile::tempdir().unwrap();
    let package = |name: &str, component: &[u8], manifest: &str| {
        let folder = directory.path().join(name);
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("extension.wasm"), component).unwrap();
        std::fs::write(folder.join("kubeslop-extension.yaml"), manifest).unwrap();
        folder
    };
    let argocd = package("argocd", &bytes, MANIFEST);
    std::fs::write(argocd.join("config.json"), r#"{"url":"https://cd"}"#).unwrap();
    package("broken", b"not a component", MANIFEST);
    package(
        "impostor",
        &bytes,
        &MANIFEST.replace("nz.laspruca.kubeslop.argocd", "nz.example.other"),
    );
    let loaded = load_directory(directory.path(), Limits::default());
    assert_eq!(
        loaded.len(),
        1,
        "the broken one and the impostor are left out"
    );
    assert_eq!(loaded[0].config, json!({ "url": "https://cd" }));
    assert!(loaded[0].manifest.is_some());
}

#[test]
#[ignore = "needs script/build-extension gcp"]
fn the_cloud_monitoring_component_finds_and_asks_through_the_host() {
    let bytes = built("gcp").expect("run script/build-extension gcp first");
    let extension = Arc::new(WasmExtension::load(&bytes, Limits::default()).unwrap());
    let loaded = Loaded::shared(extension, Value::Null);
    assert!(loaded.info.has_metrics());
    let host = Arc::new(Fake::default());
    let cluster = Target {
        context: "gke_acme_us-west2_main".into(),
        object: None,
    };
    let MetricsAnswer::Found(Some(found)) = loaded
        .runnable
        .metrics(host.clone(), &cluster, &MetricsRequest::Find)
        .unwrap()
    else {
        panic!("a GKE cluster is found by its name");
    };
    let queries = loaded
        .runnable
        .metrics(
            host.clone(),
            &cluster,
            &MetricsRequest::Queries {
                source: found.source.clone(),
                namespace: "shop".into(),
                pods: "web-.*".into(),
                step: 60,
            },
        )
        .unwrap();
    assert!(matches!(queries, MetricsAnswer::Queries { cpu, .. } if cpu.contains("project_id=\"acme\"")));
    let range = loaded
        .runnable
        .metrics(
            host.clone(),
            &cluster,
            &MetricsRequest::Range {
                source: found.source,
                query: "query=up".into(),
            },
        )
        .unwrap();
    assert!(matches!(range, MetricsAnswer::Range(answer) if answer["status"] == "success"));
    let fetched = host.fetched.lock().unwrap();
    assert_eq!(fetched.len(), 1);
    assert_eq!(fetched[0].credentials.as_deref(), Some(GOOGLE));
}

#[test]
fn what_isnt_a_component_is_refused() {
    let error = WasmExtension::load(b"\0asm nonsense", Limits::default())
        .err()
        .unwrap();
    assert_eq!(error.kind, ErrorKind::Invalid);
}
