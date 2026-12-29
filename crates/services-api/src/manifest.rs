//! What an installed extension says about itself before it runs: who it is, who publishes it,
//! and what it may do. The host holds it to that, whatever the extension's code tries.

use serde::{Deserialize, Serialize};

/// The `kubeslop-extension.yaml` that goes with every installed extension.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    /// Reverse DNS, such as `nz.laspruca.kubeslop.argocd`. The extension must say the same.
    pub id: String,
    pub name: String,
    pub version: String,
    /// The GitHub account that publishes it.
    #[serde(default)]
    pub owner: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub permissions: Permissions,
    #[serde(default)]
    pub limits: ManifestLimits,
}

/// What an extension may ask of the cluster, on top of what the person looking may do. Both
/// have to allow a request for it to be made.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Permissions {
    /// Written as RBAC rules are.
    #[serde(default)]
    pub kubernetes: Vec<Rule>,
    /// Whether it may read or change Secrets, which no rule grants by itself.
    #[serde(default)]
    pub secrets: bool,
    /// The hosts it may make HTTP requests to, such as `monitoring.googleapis.com`. Nothing
    /// else outside the cluster can be reached. `*.example.com` names every host under
    /// `example.com`, but not `example.com` itself.
    #[serde(default)]
    pub http: Vec<String>,
    /// Credentials kubeslop may add to its HTTP requests, without the extension seeing them:
    /// `google`, for whoever is signed in to Google Cloud for the cluster.
    #[serde(default)]
    pub credentials: Vec<String>,
    /// Whether a kubeslop server may let it decide who is signed in, and so as whom the server
    /// acts. Only a server asks, and only of the extension its settings name.
    #[serde(default)]
    pub authenticate: bool,
}

/// Credentials for Google APIs: those of `gke-gcloud-auth-plugin` where kubeconfig signs in
/// with it, and the pod's Google service account in a cluster.
pub const GOOGLE: &str = "google";

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Rule {
    /// `""` for the core group; `*` for any.
    #[serde(default)]
    pub api_groups: Vec<String>,
    /// Such as `pods`, `pods/log`, or `*`.
    pub resources: Vec<String>,
    /// `get`, `list`, `watch`, `create`, `update`, `patch`, `delete`, `deletecollection`, or `*`.
    pub verbs: Vec<String>,
}

/// What an instance may use, if less than the host allows.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManifestLimits {
    /// Such as `64Mi`.
    #[serde(default)]
    pub memory: Option<String>,
    /// Such as `30s`.
    #[serde(default)]
    pub timeout: Option<String>,
}

const READING: [&str; 3] = ["get", "list", "watch"];
/// Subresources that reach into what runs, rather than describe it.
const REACHING: [&str; 5] = ["exec", "attach", "portforward", "proxy", "token"];

impl Rule {
    fn names(list: &[String], name: &str) -> bool {
        list.iter().any(|item| item == "*" || item == name)
    }

    /// Subresources that reach into what runs are only covered when named: `*` doesn't reach
    /// them, so that reading everything stays reading.
    fn covers_resource(&self, resource: &str) -> bool {
        if reaches(resource) {
            return self.resources.iter().any(|item| item == resource);
        }
        self.resources.iter().any(|item| {
            item == "*"
                || item == resource
                || item
                    .strip_suffix("/*")
                    .is_some_and(|parent| resource.split('/').next() == Some(parent))
        })
    }

    pub fn allows(&self, group: &str, resource: &str, verb: &str) -> bool {
        Self::names(&self.api_groups, group)
            && self.covers_resource(resource)
            && Self::names(&self.verbs, verb)
    }

    fn writes(&self) -> bool {
        self.verbs
            .iter()
            .any(|verb| !READING.contains(&verb.as_str()))
    }
}

impl Permissions {
    /// Whether a request for `verb` on `resource` in `group` is within these.
    pub fn allows(&self, group: &str, resource: &str, verb: &str) -> bool {
        let secret = group.is_empty() && resource.split('/').next() == Some("secrets");
        (!secret || self.secrets)
            && self
                .kubernetes
                .iter()
                .any(|rule| rule.allows(group, resource, verb))
    }

    /// Whether it may make HTTP requests to `host`.
    pub fn reaches_host(&self, host: &str) -> bool {
        let host = host.to_ascii_lowercase();
        self.http.iter().any(|allowed| {
            let allowed = allowed.to_ascii_lowercase();
            match allowed.strip_prefix("*.") {
                Some(domain) => host
                    .strip_suffix(domain)
                    .and_then(|label| label.strip_suffix('.'))
                    .is_some_and(|label| !label.is_empty()),
                None => allowed == host,
            }
        })
    }

    /// Whether kubeslop may sign its HTTP requests with `credentials`.
    pub fn may_use(&self, credentials: &str) -> bool {
        self.credentials
            .iter()
            .any(|allowed| allowed == credentials)
    }

    /// Whether it could take over more than it shows: read Secrets, act with somebody's
    /// credentials outside the cluster, change who may do what, act as somebody else, decide
    /// who is signed in, write anything at all, or reach into what runs. A store won't list
    /// such an extension unless its packages are signed, and installing one is asked about.
    pub fn privileged(&self) -> bool {
        self.secrets
            || self.authenticate
            || !self.credentials.is_empty()
            || self.kubernetes.iter().any(|rule| {
                let any_verb = rule.verbs.iter().any(|verb| verb == "*");
                let any_resource = rule.resources.iter().any(|resource| resource == "*");
                let rbac = rule
                    .api_groups
                    .iter()
                    .any(|group| group == "*" || group == "rbac.authorization.k8s.io");
                let reaching = rule.resources.iter().any(|resource| reaches(resource));
                any_verb
                    || rule
                        .verbs
                        .iter()
                        .any(|verb| verb == "impersonate" || verb == "escalate" || verb == "bind")
                    || (rule.writes() && (any_resource || rbac))
                    || (reaching
                        && rule
                            .verbs
                            .iter()
                            .any(|verb| verb != "list" && verb != "watch"))
            })
    }
}

fn reaches(resource: &str) -> bool {
    resource
        .split_once('/')
        .is_some_and(|(_, sub)| REACHING.contains(&sub))
}

impl Manifest {
    /// Memory in bytes, from a quantity such as `64Mi` or `100M`.
    pub fn memory(&self) -> Option<usize> {
        quantity(self.limits.memory.as_deref()?)
    }

    /// Seconds, from a duration such as `30s` or `2m`.
    pub fn timeout_seconds(&self) -> Option<u64> {
        let text = self.limits.timeout.as_deref()?.trim();
        let (number, unit) = text.split_at(text.find(|c: char| !c.is_ascii_digit())?);
        let number: u64 = number.parse().ok()?;
        match unit {
            "s" => Some(number),
            "m" => number.checked_mul(60),
            _ => None,
        }
    }

    /// Whether the id is reverse DNS: at least two dot-separated parts of lowercase letters,
    /// digits and hyphens.
    pub fn id_is_valid(id: &str) -> bool {
        let parts: Vec<_> = id.split('.').collect();
        parts.len() >= 2
            && parts.iter().all(|part| {
                !part.is_empty()
                    && !part.starts_with('-')
                    && part.bytes().all(|byte| {
                        byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'
                    })
            })
    }
}

fn quantity(text: &str) -> Option<usize> {
    let text = text.trim();
    let split = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let number: usize = number.parse().ok()?;
    let scale: usize = match unit {
        "" => 1,
        "Ki" => 1 << 10,
        "Mi" => 1 << 20,
        "Gi" => 1 << 30,
        "k" | "K" => 1_000,
        "M" => 1_000_000,
        "G" => 1_000_000_000,
        _ => return None,
    };
    number.checked_mul(scale)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(groups: &[&str], resources: &[&str], verbs: &[&str]) -> Rule {
        let strings = |list: &[&str]| list.iter().map(|item| item.to_string()).collect();
        Rule {
            api_groups: strings(groups),
            resources: strings(resources),
            verbs: strings(verbs),
        }
    }

    #[test]
    fn rules_are_matched_as_rbac_matches_them() {
        let permissions = Permissions {
            kubernetes: vec![
                rule(&["argoproj.io"], &["applications"], &["get", "patch"]),
                rule(&[""], &["pods", "pods/log"], &["get", "list"]),
                rule(&["apps"], &["deployments/*"], &["get"]),
            ],
            secrets: false,
            ..Permissions::default()
        };
        assert!(permissions.allows("argoproj.io", "applications", "patch"));
        assert!(!permissions.allows("argoproj.io", "applications", "delete"));
        assert!(!permissions.allows("argoproj.io", "appprojects", "get"));
        assert!(permissions.allows("", "pods/log", "get"));
        assert!(!permissions.allows("", "pods/exec", "get"));
        assert!(permissions.allows("apps", "deployments/scale", "get"));
        assert!(!permissions.privileged());
    }

    #[test]
    fn secrets_need_saying_so() {
        let mut permissions = Permissions {
            kubernetes: vec![rule(&["*"], &["*"], &["get"])],
            secrets: false,
            ..Permissions::default()
        };
        assert!(permissions.allows("", "configmaps", "get"));
        assert!(!permissions.allows("", "secrets", "get"));
        permissions.secrets = true;
        assert!(permissions.allows("", "secrets", "get"));
        assert!(permissions.privileged());
    }

    #[test]
    fn hosts_and_credentials_are_only_what_is_named() {
        let permissions = Permissions {
            http: vec!["monitoring.googleapis.com".into()],
            ..Permissions::default()
        };
        assert!(permissions.reaches_host("Monitoring.googleapis.com"));
        assert!(!permissions.reaches_host("example.com"));
        assert!(!permissions.may_use(GOOGLE));
        // Reaching a host is said at install; acting as somebody there needs signing.
        assert!(!permissions.privileged());
        let signed_in = Permissions {
            credentials: vec![GOOGLE.into()],
            ..permissions
        };
        assert!(signed_in.may_use(GOOGLE));
        assert!(signed_in.privileged());
    }

    #[test]
    fn a_wildcard_names_the_hosts_under_a_domain() {
        let permissions = Permissions {
            http: vec!["*.cloudflareaccess.com".into()],
            ..Permissions::default()
        };
        assert!(permissions.reaches_host("team.cloudflareaccess.com"));
        assert!(permissions.reaches_host("Team.CloudflareAccess.com"));
        assert!(permissions.reaches_host("a.b.cloudflareaccess.com"));
        assert!(!permissions.reaches_host("cloudflareaccess.com"));
        assert!(!permissions.reaches_host(".cloudflareaccess.com"));
        assert!(!permissions.reaches_host("evilcloudflareaccess.com"));
        assert!(!permissions.reaches_host("cloudflareaccess.com.evil.example"));
    }

    #[test]
    fn deciding_who_is_signed_in_is_privileged() {
        let permissions = Permissions {
            authenticate: true,
            ..Permissions::default()
        };
        assert!(permissions.privileged());
        assert!(!Permissions::default().privileged());
    }

    #[test]
    fn privileged_extensions_are_told_apart() {
        let privileged = |rules: Vec<Rule>| {
            Permissions {
                kubernetes: rules,
                secrets: false,
                ..Permissions::default()
            }
            .privileged()
        };
        assert!(!privileged(vec![rule(
            &["*"],
            &["*"],
            &["get", "list", "watch"]
        )]));
        assert!(privileged(vec![rule(&["*"], &["*"], &["patch"])]));
        assert!(privileged(vec![rule(&["apps"], &["deployments"], &["*"])]));
        assert!(privileged(vec![rule(
            &["rbac.authorization.k8s.io"],
            &["rolebindings"],
            &["create"]
        )]));
        assert!(privileged(vec![rule(&[""], &["pods/exec"], &["create"])]));
        assert!(privileged(vec![rule(&[""], &["users"], &["impersonate"])]));
        assert!(!privileged(vec![rule(
            &["argoproj.io"],
            &["applications"],
            &["get", "patch"]
        )]));
    }

    #[test]
    fn limits_and_ids_are_read() {
        let manifest: Manifest = serde_yaml_like(
            r#"{"id":"nz.example.hello","name":"Hello","version":"1.0.0","limits":{"memory":"32Mi","timeout":"2m"}}"#,
        );
        assert_eq!(manifest.memory(), Some(32 << 20));
        assert_eq!(manifest.timeout_seconds(), Some(120));
        assert!(Manifest::id_is_valid("nz.laspruca.kubeslop.argocd"));
        assert!(!Manifest::id_is_valid("argocd"));
        assert!(!Manifest::id_is_valid("nz.Example.x"));
        assert!(!Manifest::id_is_valid("nz..x"));
    }

    fn serde_yaml_like(json: &str) -> Manifest {
        serde_json::from_str(json).expect("a manifest")
    }
}
