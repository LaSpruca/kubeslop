//! Signing people in to a server with an extension, such as one that checks the token Cloudflare
//! Access adds to every request it lets through.
//!
//! The extension only says who sent a request. The server then acts as them, so the cluster's
//! own role bindings decide what they may do. Only a server asks, only the one extension its
//! settings name, and only if that extension contributes an authenticator and its manifest
//! allows `authenticate`. Anything else refuses everybody: there is no falling back to the
//! server's own permissions.

use std::sync::Arc;

use kubeslop_extension::{
    AuthenticateRequest, ClusterInfo, Host, HttpRequest, HttpResponse, KubeRequest, Level, Verdict,
};
use parking_lot::Mutex;
use serde_json::Value;
use services_api::{ErrorKind, Permissions, ServiceError};
use tokio::runtime::Handle;

use crate::{
    extensions::{Extensions, Loaded, reachable},
    outbound::{self, Destination},
};

/// Asks the extension called `id` who sent each request.
#[derive(Clone)]
pub struct Authenticator {
    extensions: Extensions,
    id: String,
    runtime: Handle,
    /// What the extension asked to keep, such as signing keys, for the version that asked.
    kept: Arc<Mutex<Option<(String, Value)>>>,
}

impl std::fmt::Debug for Authenticator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Authenticator").field(&self.id).finish()
    }
}

impl Authenticator {
    pub fn new(extensions: Extensions, id: impl Into<String>, runtime: Handle) -> Self {
        Self {
            extensions,
            id: id.into(),
            runtime,
            kept: Arc::default(),
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    /// Who sent a request with these headers. An error means nobody can be signed in now, such
    /// as while the extension isn't installed yet.
    pub async fn authenticate(
        &self,
        headers: Vec<(String, String)>,
    ) -> Result<Verdict, ServiceError> {
        let loaded = self.usable()?;
        let version = loaded.info.version.clone();
        let kept = match &*self.kept.lock() {
            Some((kept_for, kept)) if *kept_for == version => kept.clone(),
            _ => Value::Null,
        };
        let request = AuthenticateRequest { headers, kept };
        let host = Arc::new(SigningInHost {
            extension: loaded.info.id.clone(),
            config: loaded.config.clone(),
            permissions: loaded
                .manifest
                .as_ref()
                .map(|manifest| manifest.permissions.clone()),
            runtime: self.runtime.clone(),
        });
        let runnable = loaded.runnable.clone();
        let answer = self
            .runtime
            .spawn_blocking(move || runnable.authenticate(host, &request))
            .await
            .map_err(|error| ServiceError::new(ErrorKind::Other, error.to_string()))??;
        if let Some(keep) = answer.keep {
            *self.kept.lock() = Some((version, keep));
        }
        match answer.verdict {
            Verdict::SignedIn { user, .. } if user.trim().is_empty() => {
                Ok(Verdict::Unauthenticated {
                    reason: format!("{} signed in somebody without a name", self.id),
                })
            }
            verdict => Ok(verdict),
        }
    }

    /// The extension, if it may sign people in.
    fn usable(&self) -> Result<Loaded, ServiceError> {
        let unavailable = |why: String| ServiceError::new(ErrorKind::Disconnected, why);
        let loaded = self.extensions.find(&self.id).map_err(|_| {
            unavailable(format!(
                "{} signs people in here, but it isn't installed yet",
                self.id
            ))
        })?;
        if !loaded.info.authenticates() {
            return Err(unavailable(format!("{} doesn't sign people in", self.id)));
        }
        if let Some(manifest) = &loaded.manifest
            && !manifest.permissions.authenticate
        {
            return Err(unavailable(format!(
                "{}'s manifest doesn't let it sign people in",
                self.id
            )));
        }
        Ok(loaded)
    }
}

/// What an extension reaches while it signs somebody in: its settings, and the hosts its
/// manifest names, but no cluster, as there is nobody yet to act as.
struct SigningInHost {
    extension: String,
    config: Value,
    permissions: Option<Permissions>,
    runtime: Handle,
}

impl Host for SigningInHost {
    fn kubernetes(&self, _: KubeRequest) -> Result<Value, ServiceError> {
        Err(ServiceError::new(
            ErrorKind::Forbidden,
            "An extension can't reach the cluster while it signs somebody in",
        ))
    }

    fn config(&self) -> Value {
        self.config.clone()
    }

    fn log(&self, level: Level, message: &str) {
        let level = match level {
            Level::Error => log::Level::Error,
            Level::Warn => log::Level::Warn,
            Level::Info => log::Level::Info,
            Level::Debug => log::Level::Debug,
        };
        log::log!(level, "{}: {message}", self.extension);
    }

    fn cluster(&self) -> ClusterInfo {
        ClusterInfo {
            context: "".into(),
            kubeconfig_names: Vec::new(),
            in_cluster: true,
        }
    }

    fn fetch(&self, request: HttpRequest) -> Result<HttpResponse, ServiceError> {
        let destination = Destination::parse(&request.url)?;
        if let Some(permissions) = &self.permissions {
            reachable(permissions, &destination, request.credentials.as_deref())?;
        }
        self.runtime
            .block_on(async move { outbound::fetch_unsigned(request).await })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use kubeslop_extension::{
        ActionResult, AuthenticateAnswer, AuthenticatorContribution, Contribution, Error,
        Extension, ExtensionInfo, Target, UiNode, json,
    };
    use services_api::Manifest;

    use super::*;

    /// Signs in whoever the `x-user` header names, and counts what it was handed to keep.
    struct ByHeader {
        contributes: bool,
    }

    impl Extension for ByHeader {
        fn info(&self) -> ExtensionInfo {
            ExtensionInfo {
                id: "nz.example.by-header".into(),
                name: "By header".into(),
                version: "1.0.0".into(),
                contributions: match self.contributes {
                    true => vec![Contribution::Authenticator(AuthenticatorContribution {
                        name: "Headers".into(),
                    })],
                    false => Vec::new(),
                },
            }
        }

        fn render(&self, _: &dyn Host, _: &Target, _: &str, _: &Value) -> Result<UiNode, Error> {
            Ok(UiNode::text(""))
        }

        fn invoke(
            &self,
            _: &dyn Host,
            _: &Target,
            _: &str,
            _: &Value,
        ) -> Result<ActionResult, Error> {
            Ok(ActionResult::default())
        }

        fn authenticate(
            &self,
            host: &dyn Host,
            request: &AuthenticateRequest,
        ) -> Result<AuthenticateAnswer, Error> {
            assert!(
                host.kubernetes(
                    serde_json::from_value(json!({
                        "context": "", "method": "Get", "path": "/api/v1/pods"
                    }))
                    .unwrap()
                )
                .is_err()
            );
            let calls = request.kept["calls"].as_u64().unwrap_or(0) + 1;
            let verdict = match request.header("x-user") {
                Some(user) => Verdict::SignedIn {
                    user: user.into(),
                    groups: vec!["devs".into()],
                    expires: None,
                },
                None => Verdict::Unauthenticated {
                    reason: "nobody".into(),
                },
            };
            Ok(AuthenticateAnswer::new(verdict).keeping(json!({ "calls": calls })))
        }
    }

    fn loaded(contributes: bool, manifest: Option<bool>) -> Loaded {
        let loaded = Loaded::new(ByHeader { contributes }, Value::Null);
        match manifest {
            Some(authenticate) => loaded.with_manifest(Manifest {
                id: "nz.example.by-header".into(),
                permissions: Permissions {
                    authenticate,
                    ..Permissions::default()
                },
                ..Manifest::default()
            }),
            None => loaded,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_named_extension_says_who_is_signed_in_and_keeps_what_it_asks() {
        let extensions = Extensions::default();
        let authenticator = Authenticator::new(
            extensions.clone(),
            "nz.example.by-header",
            Handle::current(),
        );
        // Not installed yet: nobody gets in.
        let error = authenticator.authenticate(Vec::new()).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Disconnected);

        extensions.set(vec![loaded(true, Some(true))]);
        let headers = vec![("x-user".to_string(), "ana@example.com".to_string())];
        assert_eq!(
            authenticator.authenticate(headers).await.unwrap(),
            Verdict::SignedIn {
                user: "ana@example.com".into(),
                groups: vec!["devs".into()],
                expires: None
            }
        );
        assert!(matches!(
            authenticator.authenticate(Vec::new()).await.unwrap(),
            Verdict::Unauthenticated { .. }
        ));
        let kept = authenticator.kept.lock().clone().unwrap();
        assert_eq!(kept, ("1.0.0".to_string(), json!({ "calls": 2 })));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn only_an_extension_allowed_to_sign_people_in_is_asked() {
        let extensions = Extensions::default();
        let authenticator = Authenticator::new(
            extensions.clone(),
            "nz.example.by-header",
            Handle::current(),
        );
        let headers = || vec![("x-user".to_string(), "ana@example.com".to_string())];
        for refused in [loaded(true, Some(false)), loaded(false, Some(true))] {
            extensions.set(vec![refused]);
            assert!(authenticator.authenticate(headers()).await.is_err());
        }
        // Compiled in, it is trusted as the rest of kubeslop is.
        extensions.set(vec![loaded(true, None)]);
        assert!(authenticator.authenticate(headers()).await.is_ok());
    }
}
