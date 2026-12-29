//! Extension stores: the index a store publishes, and what the interface shows of it.
//!
//! A store is a static site. Its `index.json` lists every extension and version it accepted,
//! each version pinned to the digest of its package, and `index.json.sig` signs the index with
//! the store's key. Packages are OCI artifacts, signed by their publishers.

use serde::{Deserialize, Serialize};

use crate::{KindMatch, Manifest};

/// Where a store is, and the key its index must be signed with.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoreSource {
    pub name: String,
    /// The site, such as `https://laspruca.github.io/kubeslop-extensions/`.
    pub url: String,
    /// An OpenSSH public key, such as `ssh-ed25519 AAAA…`.
    pub public_key: String,
}

impl StoreSource {
    /// The store kubeslop knows without being told.
    pub fn default_store() -> Self {
        Self {
            name: "kubeslop".into(),
            url: "https://laspruca.github.io/kubeslop-extensions/".into(),
            public_key: DEFAULT_STORE_KEY.into(),
        }
    }

    pub fn index_url(&self) -> String {
        format!("{}/index.json", self.url.trim_end_matches('/'))
    }
}

/// The key the default store signs its index with.
pub const DEFAULT_STORE_KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIENkrYdvw/B7mJJNY5Rtn/S7oqW+gbrJbz8SNNAT0Sz2 kubeslop-extensions store";

/// What signatures are made for, so that one made for something else can't be passed off.
pub const STORE_NAMESPACE: &str = "kubeslop-store";
pub const PACKAGE_NAMESPACE: &str = "kubeslop-extension";

/// The media types of a package's layers.
pub const COMPONENT_MEDIA_TYPE: &str = "application/vnd.kubeslop.extension.component.v1+wasm";
pub const MANIFEST_MEDIA_TYPE: &str = "application/vnd.kubeslop.extension.manifest.v1+yaml";
/// The artifact type of a package.
pub const PACKAGE_ARTIFACT_TYPE: &str = "application/vnd.kubeslop.extension.v1";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoreIndex {
    /// Of this format.
    pub format: u32,
    /// RFC 3339. An index past it is refused, so an old one can't be served forever.
    pub expires: String,
    pub extensions: Vec<IndexEntry>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexEntry {
    pub id: String,
    pub name: String,
    /// The GitHub account that publishes it.
    pub owner: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub homepage: String,
    #[serde(default)]
    pub keywords: Vec<String>,
    /// What in a cluster suggests it is wanted.
    #[serde(default)]
    pub detect: Vec<Detect>,
    /// The publisher's OpenSSH public key, when packages are signed.
    #[serde(default)]
    pub public_key: Option<String>,
    /// Newest first.
    pub versions: Vec<IndexVersion>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexVersion {
    pub version: String,
    /// Where the package is, pinned to its digest: `ghcr.io/owner/name@sha256:…`.
    pub package: String,
    /// The publisher's SSH signature of the digest, when the entry has a public key.
    #[serde(default)]
    pub signature: Option<String>,
    /// The package's manifest, as checked when the store accepted it.
    pub manifest: Manifest,
}

/// Something in a cluster that suggests an extension is wanted.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Detect {
    /// A kind the cluster serves, such as Argo CD's Applications.
    Kind(KindMatch),
}

impl IndexEntry {
    pub fn latest(&self) -> Option<&IndexVersion> {
        self.versions.first()
    }

    pub fn version(&self, version: &str) -> Option<&IndexVersion> {
        self.versions.iter().find(|entry| entry.version == version)
    }
}

/// The store built-in extensions are listed under: they come with kubeslop, and installing one
/// only turns it back on.
pub const BUILT_IN: &str = "built-in";

/// An extension as the interface lists it: from a store, and whether it is installed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Listing {
    pub store: String,
    pub entry: IndexEntry,
    /// The version installed, if one is.
    #[serde(default)]
    pub installed: Option<String>,
}

impl Listing {
    /// One built into kubeslop, as the interface lists it beside the stores'.
    pub fn built_in(info: &crate::ExtensionInfo, installed: bool) -> Self {
        Self {
            store: BUILT_IN.into(),
            entry: IndexEntry {
                id: info.id.clone(),
                name: info.name.clone(),
                owner: "kubeslop".into(),
                description: "Comes with kubeslop.".into(),
                homepage: String::new(),
                keywords: Vec::new(),
                detect: Vec::new(),
                public_key: None,
                versions: vec![IndexVersion {
                    version: info.version.clone(),
                    package: String::new(),
                    signature: None,
                    manifest: crate::Manifest {
                        id: info.id.clone(),
                        name: info.name.clone(),
                        version: info.version.clone(),
                        ..crate::Manifest::default()
                    },
                }],
            },
            installed: installed.then(|| info.version.clone()),
        }
    }

    pub fn is_built_in(&self) -> bool {
        self.store == BUILT_IN
    }

    pub fn privileged(&self) -> bool {
        self.entry
            .latest()
            .is_some_and(|version| version.manifest.permissions.privileged())
    }

    pub fn signed(&self) -> bool {
        self.entry.public_key.is_some()
    }
}

/// What installing an extension looked like.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Installed {
    /// It is installed and loaded.
    Loaded,
    /// The server installs only what its Helm values list: this is the entry to add.
    AddToValues(String),
}

/// The `extensions:` entry of the Helm chart's values for an extension.
pub fn values_snippet(id: &str, version: &str, store: &str) -> String {
    if store == BUILT_IN {
        return format!("builtinExtensions:\n  {id}: {{}}\n");
    }
    let store = match store {
        "kubeslop" => String::new(),
        store => format!("\n    store: {store}"),
    };
    format!("extensions:\n  - id: {id}\n    version: {version}{store}\n    config: {{}}\n")
}
