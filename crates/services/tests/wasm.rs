//! A real extension, built to WebAssembly, run through the host.
#![cfg(feature = "wasm")]
#![allow(clippy::unwrap_used)]

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

use kubeslop_extension::{
    AuthenticateRequest, ClusterInfo, GOOGLE, Host, HttpRequest, HttpResponse, KubeRequest, Level,
    Method, MetricsAnswer, MetricsRequest, Target,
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
    assert!(
        matches!(queries, MetricsAnswer::Queries { cpu, .. } if cpu.contains("project_id=\"acme\""))
    );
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

#[test]
#[ignore = "needs script/build-extension argocd"]
fn components_say_which_interface_they_were_built_against() {
    let bytes = component().expect("run script/build-extension argocd first");
    let extension = WasmExtension::load(&bytes, Limits::default()).unwrap();
    assert_eq!(extension.interface(), "0.3.0");
}

/// The Argo CD extension as it was built before 0.3.0, as the store still lists it. Make it
/// with `cargo build --release --target wasm32-wasip2` in `extensions/argocd` of a checkout of
/// a commit from before then, such as 32708e0, and copy it here.
#[test]
#[ignore = "needs target/extensions/legacy/argocd-0.2.0.wasm, built from before 0.3.0"]
fn extensions_built_against_0_2_0_still_load_and_run() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/extensions/legacy/argocd-0.2.0.wasm");
    let bytes = std::fs::read(path).expect("build the legacy component first");
    let extension = Arc::new(WasmExtension::load(&bytes, Limits::default()).unwrap());
    assert_eq!(extension.interface(), "0.2.0");
    let loaded = Loaded::shared(extension, Value::Null);
    assert_eq!(loaded.info.id, "nz.laspruca.kubeslop.argocd");
    let host = Arc::new(Fake::default());
    let view = loaded
        .runnable
        .render(host.clone(), &target(), "sync", &Value::Null)
        .unwrap();
    assert!(matches!(view, UiNode::Stack(_)));
    // It can't be asked what it never offered.
    let refused = loaded
        .runnable
        .authenticate(host, &AuthenticateRequest::default())
        .unwrap_err();
    assert_eq!(refused.kind, ErrorKind::Unsupported);
}

mod cloudflare_access {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD as BASE64};
    use kubeslop_extension::{AuthenticateRequest, Verdict};
    use rsa::{
        RsaPrivateKey,
        pkcs1v15::SigningKey,
        signature::{SignatureEncoding as _, Signer as _},
        traits::PublicKeyParts as _,
    };
    use sha2::Sha256;

    use super::*;

    const TEAM: &str = "https://your-team.cloudflareaccess.com";
    const AUD: &str = "an-aud-tag";

    /// Publishes one key, as a team's certs endpoint does.
    struct Team {
        key: RsaPrivateKey,
        fetched: Mutex<Vec<String>>,
    }

    impl Host for Team {
        fn kubernetes(&self, _: KubeRequest) -> Result<Value, ServiceError> {
            Err(ServiceError::new(ErrorKind::Forbidden, "no cluster"))
        }

        fn config(&self) -> Value {
            json!({ "teamDomain": "your-team.cloudflareaccess.com", "audience": AUD,
                "claims": { "custom": { "groups": "admin" } },
                "identity": { "user": "email", "group": "custom.groups" } })
        }

        fn log(&self, _: Level, _: &str) {}

        fn cluster(&self) -> ClusterInfo {
            ClusterInfo {
                context: "".into(),
                kubeconfig_names: Vec::new(),
                in_cluster: true,
            }
        }

        fn fetch(&self, request: HttpRequest) -> Result<HttpResponse, ServiceError> {
            self.fetched.lock().unwrap().push(request.url.clone());
            let public = self.key.to_public_key();
            let body = json!({ "keys": [{
                "kid": "one", "kty": "RSA", "alg": "RS256",
                "n": BASE64.encode(public.n().to_bytes_be()),
                "e": BASE64.encode(public.e().to_bytes_be()),
            }]});
            Ok(HttpResponse {
                status: 200,
                headers: Vec::new(),
                body: body.to_string(),
            })
        }
    }

    fn token(key: &RsaPrivateKey, groups: &[&str]) -> String {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let header = BASE64.encode(json!({ "alg": "RS256", "kid": "one" }).to_string());
        let claims = json!({
            "aud": [AUD], "iss": TEAM, "email": "you@example.com", "type": "app",
            "iat": now, "nbf": now, "exp": now + 600, "custom": { "groups": groups },
        });
        let signed = format!("{header}.{}", BASE64.encode(claims.to_string()));
        let signature = SigningKey::<Sha256>::new(key.clone()).sign(signed.as_bytes());
        format!("{signed}.{}", BASE64.encode(signature.to_bytes()))
    }

    #[test]
    #[ignore = "needs script/build-extension cloudflare-access"]
    fn the_cloudflare_access_component_checks_tokens_through_the_host() {
        let bytes =
            built("cloudflare-access").expect("run script/build-extension cloudflare-access first");
        let extension = Arc::new(WasmExtension::load(&bytes, Limits::default()).unwrap());
        let loaded = Loaded::shared(extension, Value::Null);
        assert!(loaded.info.authenticates());
        let team = Arc::new(Team {
            key: RsaPrivateKey::new(&mut rand::thread_rng(), 2048).unwrap(),
            fetched: Mutex::default(),
        });
        let ask = |token: String, kept: Value| {
            let request = AuthenticateRequest {
                headers: vec![("cf-access-jwt-assertion".into(), token)],
                kept,
            };
            loaded
                .runnable
                .authenticate(team.clone(), &request)
                .unwrap()
        };

        let answer = ask(token(&team.key, &["admin"]), Value::Null);
        let Verdict::SignedIn {
            user,
            groups,
            expires,
        } = answer.verdict
        else {
            panic!(
                "signed in, by the component's own clock: {:?}",
                answer.verdict
            );
        };
        assert_eq!(user, "you@example.com");
        assert_eq!(groups, vec!["admin".to_string()]);
        assert!(expires.is_some());
        // The keys it fetched are kept for it, and used again.
        let kept = answer.keep.expect("the keys to keep");
        assert!(matches!(
            ask(token(&team.key, &["admin"]), kept.clone()).verdict,
            Verdict::SignedIn { .. }
        ));
        assert_eq!(
            team.fetched.lock().unwrap().as_slice(),
            [format!("{TEAM}/cdn-cgi/access/certs")]
        );

        // Without the claim the settings ask for.
        assert!(matches!(
            ask(token(&team.key, &["others"]), kept.clone()).verdict,
            Verdict::Forbidden { .. }
        ));
        // Signed by somebody else.
        let stranger = RsaPrivateKey::new(&mut rand::thread_rng(), 2048).unwrap();
        assert!(matches!(
            ask(token(&stranger, &["admin"]), kept).verdict,
            Verdict::Unauthenticated { .. }
        ));
    }
}
