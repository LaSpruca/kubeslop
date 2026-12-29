//! Writes kubeslop extensions.
//!
//! An extension implements [`Extension`]: it says where it adds to the interface, draws views as
//! [`UiNode`] trees and runs actions. Everything it learns about a cluster it asks of the
//! [`Host`], which acts as the person looking, so the cluster decides what they may see and do.
//!
//! The same code runs compiled into kubeslop or as a WebAssembly component loaded at runtime;
//! the host differs, the extension doesn't.

#[cfg(feature = "guest")]
pub mod guest;

use serde::{Deserialize, Serialize};
pub use serde_json::{self, Value, json};
pub use services_api::{
    ActionResult, AuthenticatorContribution, Button, ContextId, Contribution, ErrorKind,
    ExtensionInfo, Field, FieldKind, GOOGLE, KindId, KindMatch, MetricsContribution, ObjectAction,
    ObjectRef, ObjectTab, ServiceError as Error, SidebarPage, Tone, UiNode,
};

/// What a call is about: a cluster, and for tabs and actions an object in it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Target {
    pub context: ContextId,
    pub object: Option<ObjectRef>,
}

impl Target {
    /// The object, or an error saying the call needed one.
    pub fn object(&self) -> Result<&ObjectRef, Error> {
        self.object
            .as_ref()
            .ok_or_else(|| Error::new(ErrorKind::Invalid, "This needs an object"))
    }
}

pub trait Extension: Send + Sync + 'static {
    /// Who it is, and where it adds to the interface.
    fn info(&self) -> ExtensionInfo;

    /// Draws the view called `view`.
    fn render(
        &self,
        host: &dyn Host,
        target: &Target,
        view: &str,
        input: &Value,
    ) -> Result<UiNode, Error>;

    /// Runs the action called `action`.
    fn invoke(
        &self,
        host: &dyn Host,
        target: &Target,
        action: &str,
        input: &Value,
    ) -> Result<ActionResult, Error>;

    /// Answers for usage history, for an extension that contributes
    /// [`Contribution::Metrics`]. The target is the cluster, with no object.
    fn metrics(
        &self,
        host: &dyn Host,
        target: &Target,
        request: &MetricsRequest,
    ) -> Result<MetricsAnswer, Error> {
        let _ = (host, target, request);
        Err(Error::new(
            ErrorKind::Unsupported,
            "This extension has no usage history",
        ))
    }

    /// Says who sent a request to a kubeslop server, for an extension that contributes
    /// [`Contribution::Authenticator`]. The host reaches no cluster here: there is nobody yet
    /// to act as. It still offers [`Host::config`] and [`Host::fetch`].
    fn authenticate(
        &self,
        host: &dyn Host,
        request: &AuthenticateRequest,
    ) -> Result<AuthenticateAnswer, Error> {
        let _ = (host, request);
        Err(Error::new(
            ErrorKind::Unsupported,
            "This extension doesn't sign people in",
        ))
    }
}

/// What an extension may ask of kubeslop. Every call to the cluster is made as the person
/// looking, and only as far as the extension's manifest allows.
pub trait Host {
    fn kubernetes(&self, request: KubeRequest) -> Result<Value, Error>;
    /// The extension's settings, as whoever installed it wrote them.
    fn config(&self) -> Value;
    fn log(&self, level: Level, message: &str);
    /// The cluster the call is about.
    fn cluster(&self) -> ClusterInfo;
    /// An HTTP request to one of the hosts the manifest names, signed with credentials it
    /// names if the request asks.
    fn fetch(&self, request: HttpRequest) -> Result<HttpResponse, Error>;
}

/// The cluster a call is about.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClusterInfo {
    pub context: ContextId,
    /// The names kubeconfig gives the context and its cluster, such as
    /// `gke_PROJECT_LOCATION_CLUSTER`. Empty in a cluster.
    #[serde(default)]
    pub kubeconfig_names: Vec<String>,
    /// Whether kubeslop runs inside the cluster, as its server does.
    #[serde(default)]
    pub in_cluster: bool,
}

/// A request to somewhere outside the cluster.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HttpRequest {
    pub method: Method,
    /// `https://…`, or `http://…`.
    pub url: String,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    #[serde(default)]
    pub body: Option<String>,
    /// Credentials kubeslop signs the request with, such as [`GOOGLE`]. The extension never
    /// sees them.
    #[serde(default)]
    pub credentials: Option<String>,
}

impl HttpRequest {
    pub fn get(url: impl Into<String>) -> Self {
        Self {
            method: Method::Get,
            url: url.into(),
            headers: Vec::new(),
            body: None,
            credentials: None,
        }
    }

    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn signed_with(mut self, credentials: impl Into<String>) -> Self {
        self.credentials = Some(credentials.into());
        self
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HttpResponse {
    pub status: u16,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    /// As text; bytes that aren't UTF-8 are replaced.
    #[serde(default)]
    pub body: String,
}

impl HttpResponse {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// A question about usage history. `source` is what the extension answered `Find` with, handed
/// back, since an extension keeps nothing between calls.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum MetricsRequest {
    /// Whether the extension knows where the cluster's history is.
    Find,
    /// CPU and memory used by the containers of the pods in `namespace` matching `pods`, a
    /// regular expression, as PromQL.
    Queries {
        source: Value,
        namespace: String,
        pods: String,
        /// Seconds between points.
        step: i64,
    },
    /// The CPU requests and limits, then the memory ones, of running containers, as PromQL.
    Allotted {
        source: Value,
        namespace: String,
        pods: String,
    },
    /// Answers a range query, given as `query=…&start=…&end=…&step=…`, as Prometheus does.
    Range { source: Value, query: String },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MetricsAnswer {
    Found(Option<UsageSource>),
    Queries { cpu: String, memory: String },
    Allotted([String; 4]),
    Range(Value),
}

/// Where a cluster's usage history is.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageSource {
    /// How the charts say where usage came from.
    pub name: String,
    /// The fewest seconds between points.
    pub finest_step: i64,
    /// Whatever the extension needs to ask again, handed back with each request.
    #[serde(default)]
    pub source: Value,
}

/// The sum of `set` over `containers`, which it is part of, where every one of them has it; -1
/// where some don't, as then there is no total; and nothing where nothing is known. Zero counts
/// as left out, which is how GKE may report a limit that isn't set.
pub fn allotted(set: &str, containers: &str) -> String {
    let set = format!("({set} > 0)");
    format!(
        "(sum({set}) and (count({set}) == count({containers}))) or (count({containers}) * 0 - 1)"
    )
}

/// A request to a kubeslop server, to say who sent it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthenticateRequest {
    /// Its headers, with names in lowercase. A header sent more than once is here more than
    /// once.
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    /// What the extension answered with as `keep` last time, or null: an extension keeps
    /// nothing between calls, so signing keys it fetched are kept for it here. Kept in memory
    /// only, and shared by every request, so it holds nothing about anyone.
    #[serde(default)]
    pub kept: Value,
}

impl AuthenticateRequest {
    /// The header called `name`, if it was sent exactly once.
    pub fn header(&self, name: &str) -> Option<&str> {
        let mut found = self
            .headers
            .iter()
            .filter(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str());
        match (found.next(), found.next()) {
            (Some(value), None) => Some(value),
            _ => None,
        }
    }

    /// The cookie called `name`, from every `Cookie` header.
    pub fn cookie(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .filter(|(header, _)| header.eq_ignore_ascii_case("cookie"))
            .flat_map(|(_, value)| value.split(';'))
            .filter_map(|pair| pair.trim().split_once('='))
            .find(|(cookie, _)| *cookie == name)
            .map(|(_, value)| value)
    }
}

/// Who sent a request, if anybody, and what to keep for the next one.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthenticateAnswer {
    pub verdict: Verdict,
    /// Handed back with the next request as `kept`. `None` keeps what was kept before.
    #[serde(default)]
    pub keep: Option<Value>,
}

impl AuthenticateAnswer {
    pub fn new(verdict: Verdict) -> Self {
        Self {
            verdict,
            keep: None,
        }
    }

    pub fn keeping(mut self, keep: Value) -> Self {
        self.keep = Some(keep);
        self
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum Verdict {
    /// Somebody the extension trusts sent it. The server acts as them, with its own prefix, so
    /// the cluster's role bindings decide what they may do.
    SignedIn {
        user: String,
        #[serde(default)]
        groups: Vec<String>,
        /// When what proves it runs out, in seconds since 1970. A connection made with it is
        /// closed then, and the page connects again with whatever proves it next.
        #[serde(default)]
        expires: Option<i64>,
    },
    /// Nobody is signed in, or what says so can't be trusted. Answered with 401.
    Unauthenticated { reason: String },
    /// Somebody is signed in, but isn't let in. Answered with 403.
    Forbidden { reason: String },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct KubeRequest {
    pub context: ContextId,
    pub method: Method,
    /// As the API server addresses it, such as `/api/v1/namespaces/default/pods`.
    pub path: String,
    /// Sent as JSON; a `Patch` is a JSON merge patch.
    #[serde(default)]
    pub body: Option<Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Method {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

impl Method {
    /// Whether it changes the cluster.
    pub fn writes(self) -> bool {
        self != Self::Get
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Level {
    Error,
    Warn,
    Info,
    Debug,
}

/// Shorthands for the requests extensions make most.
pub trait HostExt: Host {
    fn get(&self, context: &ContextId, path: &str) -> Result<Value, Error> {
        self.kubernetes(KubeRequest {
            context: context.clone(),
            method: Method::Get,
            path: path.into(),
            body: None,
        })
    }

    /// Changes the fields `patch` names, leaving the rest as they are.
    fn merge_patch(&self, context: &ContextId, path: &str, patch: Value) -> Result<Value, Error> {
        self.kubernetes(KubeRequest {
            context: context.clone(),
            method: Method::Patch,
            path: path.into(),
            body: Some(patch),
        })
    }

    /// The object, as the cluster has it now.
    fn get_object(&self, object: &ObjectRef) -> Result<Value, Error> {
        self.get(&object.context, &object_path(object))
    }
}

impl<T: Host + ?Sized> HostExt for T {}

/// Where the API server keeps an object.
pub fn object_path(object: &ObjectRef) -> String {
    let collection = collection_path(&object.kind, &object.namespace);
    format!("{collection}/{}", object.name)
}

/// Where the API server lists objects of a kind, in one namespace or, with an empty one, in all.
pub fn collection_path(kind: &KindId, namespace: &str) -> String {
    let base = match &*kind.group {
        "" => format!("/api/{}", kind.version),
        group => format!("/apis/{group}/{}", kind.version),
    };
    match namespace {
        "" => format!("{base}/{}", kind.plural),
        namespace => format!("{base}/namespaces/{namespace}/{}", kind.plural),
    }
}

/// An error for a view or action an extension doesn't have.
pub fn unknown(what: &str, name: &str) -> Error {
    Error::new(
        ErrorKind::NotFound,
        format!("There is no {what} called {name}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn objects_are_found_where_the_api_server_keeps_them() {
        let object = ObjectRef {
            context: "kind".into(),
            kind: KindId::new("argoproj.io", "v1alpha1", "applications"),
            kind_name: "Application".into(),
            namespace: "argocd".into(),
            name: "shop".into(),
        };
        assert_eq!(
            object_path(&object),
            "/apis/argoproj.io/v1alpha1/namespaces/argocd/applications/shop"
        );
        assert_eq!(
            collection_path(&KindId::new("", "v1", "nodes"), ""),
            "/api/v1/nodes"
        );
    }

    #[test]
    fn headers_and_cookies_are_found_in_a_request() {
        let request = AuthenticateRequest {
            headers: vec![
                ("cf-access-jwt-assertion".into(), "token".into()),
                ("x-twice".into(), "a".into()),
                ("x-twice".into(), "b".into()),
                ("cookie".into(), "a=1; CF_Authorization=cookie".into()),
                ("cookie".into(), "b=2".into()),
            ],
            kept: Value::Null,
        };
        assert_eq!(request.header("Cf-Access-Jwt-Assertion"), Some("token"));
        // Sent twice, it can't be told which is meant.
        assert_eq!(request.header("x-twice"), None);
        assert_eq!(request.header("x-missing"), None);
        assert_eq!(request.cookie("CF_Authorization"), Some("cookie"));
        assert_eq!(request.cookie("b"), Some("2"));
        assert_eq!(request.cookie("cf_authorization"), None);
    }
}
