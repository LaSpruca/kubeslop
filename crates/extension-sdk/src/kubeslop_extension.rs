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
    ActionResult, Button, ContextId, Contribution, ErrorKind, ExtensionInfo, Field, FieldKind,
    KindId, KindMatch, ObjectAction, ObjectRef, ObjectTab, ServiceError as Error, SidebarPage,
    Tone, UiNode,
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
}

/// What an extension may ask of kubeslop. Every call to the cluster is made as the person
/// looking, and only as far as the extension's manifest allows.
pub trait Host {
    fn kubernetes(&self, request: KubeRequest) -> Result<Value, Error>;
    /// The extension's settings, as whoever installed it wrote them.
    fn config(&self) -> Value;
    fn log(&self, level: Level, message: &str);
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
}
