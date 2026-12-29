//! Extension stores: reading their signed indexes, pulling the packages they list by digest,
//! and keeping them installed.
//!
//! Trust runs in a chain. The store's key signs its index; the index pins every version to the
//! digest of its package; the publisher's key, when there is one, signs that digest. A package
//! that doesn't match its digest, an index that isn't signed or has expired, and a privileged
//! extension without a publisher's signature are all refused.

mod https;
pub mod installer;
pub mod oci;
pub mod reloader;

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use jiff::Timestamp;
use services::{
    Loaded,
    wasm::{COMPONENT, Limits, MANIFEST, load_package, read_manifest},
};
use services_api::{
    ErrorKind, Manifest, ServiceError,
    store::{
        IndexEntry, IndexVersion, PACKAGE_NAMESPACE, STORE_NAMESPACE, StoreIndex, StoreSource,
    },
};
use ssh_key::{PublicKey, SshSig};
use tokio::sync::Mutex;

pub use https::Https;

/// The index format this understands.
const FORMAT: u32 = 1;
/// How long an index is used before it is read again.
const FRESH: Duration = Duration::from_secs(600);
/// Beside a package in the cache: the digest it was pulled by.
const DIGEST: &str = "digest";

/// Checks an SSH signature, as `ssh-keygen -Y verify` would.
pub fn verify(
    public_key: &str,
    namespace: &str,
    message: &[u8],
    signature: &str,
) -> Result<(), ServiceError> {
    let refused = |why: String| ServiceError::new(ErrorKind::Forbidden, why);
    let key = PublicKey::from_openssh(public_key.trim())
        .map_err(|error| refused(format!("The public key can't be read: {error}")))?;
    let signature = SshSig::from_pem(signature.trim())
        .map_err(|error| refused(format!("The signature can't be read: {error}")))?;
    key.verify(namespace, message, &signature)
        .map_err(|_| refused("The signature doesn't match".into()))
}

/// Reads an index, if `signature` is the store's.
pub fn verify_index(
    source: &StoreSource,
    index: &[u8],
    signature: &str,
    now: Timestamp,
) -> Result<StoreIndex, ServiceError> {
    verify(&source.public_key, STORE_NAMESPACE, index, signature).map_err(|error| {
        ServiceError::new(
            error.kind,
            format!(
                "The index of {} isn't signed by its key: {}",
                source.name, error.message
            ),
        )
    })?;
    let index: StoreIndex = serde_json::from_slice(index).map_err(|error| {
        ServiceError::new(
            ErrorKind::Invalid,
            format!("The index of {} can't be read: {error}", source.name),
        )
    })?;
    if index.format != FORMAT {
        return Err(ServiceError::new(
            ErrorKind::Unsupported,
            format!(
                "The index of {} is in a format this kubeslop doesn't know",
                source.name
            ),
        ));
    }
    let expires: Timestamp = index.expires.parse().map_err(|_| {
        ServiceError::new(
            ErrorKind::Invalid,
            format!("The index of {} has no expiry", source.name),
        )
    })?;
    if expires < now {
        return Err(ServiceError::new(
            ErrorKind::Forbidden,
            format!(
                "The index of {} expired at {expires}: the store may be stale or replayed",
                source.name
            ),
        ));
    }
    Ok(index)
}

/// Checks what a version of an extension may be installed with: its publisher's signature when
/// it has a publisher's key, which a privileged one must.
pub fn verify_version(entry: &IndexEntry, version: &IndexVersion) -> Result<(), ServiceError> {
    let reference = oci::Reference::parse(&version.package)?;
    match (&entry.public_key, &version.signature) {
        (Some(key), Some(signature)) => verify(
            key,
            PACKAGE_NAMESPACE,
            reference.digest.as_bytes(),
            signature,
        )
        .map_err(|error| {
            ServiceError::new(
                error.kind,
                format!(
                    "{} {} isn't signed by its publisher: {}",
                    entry.id, version.version, error.message
                ),
            )
        }),
        (Some(_), None) => Err(ServiceError::new(
            ErrorKind::Forbidden,
            format!(
                "{} {} has no signature, though its publisher signs",
                entry.id, version.version
            ),
        )),
        (None, _) if version.manifest.permissions.privileged() => Err(ServiceError::new(
            ErrorKind::Forbidden,
            format!(
                "{} is privileged, so it has to be signed by its publisher, and it isn't",
                entry.id
            ),
        )),
        (None, _) => Ok(()),
    }
}

/// The stores kubeslop reads, and their indexes, read again every few minutes.
pub struct Stores {
    sources: Vec<StoreSource>,
    https: Https,
    indexes: Mutex<HashMap<String, (Instant, Arc<StoreIndex>)>>,
}

impl Stores {
    pub fn new(sources: Vec<StoreSource>) -> Result<Self, ServiceError> {
        Ok(Self {
            sources,
            https: Https::new()?,
            indexes: Mutex::default(),
        })
    }

    pub fn sources(&self) -> &[StoreSource] {
        &self.sources
    }

    pub fn https(&self) -> &Https {
        &self.https
    }

    fn source(&self, name: &str) -> Result<&StoreSource, ServiceError> {
        self.sources
            .iter()
            .find(|source| source.name == name)
            .ok_or_else(|| {
                ServiceError::new(
                    ErrorKind::NotFound,
                    format!("There is no store called {name}"),
                )
            })
    }

    /// A store's index, checked.
    pub async fn index(&self, name: &str) -> Result<Arc<StoreIndex>, ServiceError> {
        let source = self.source(name)?;
        if let Some((read, index)) = self.indexes.lock().await.get(name)
            && read.elapsed() < FRESH
        {
            return Ok(index.clone());
        }
        let url = source.index_url();
        let signature_url = format!("{url}.sig");
        let (index, signature) = futures::try_join!(
            self.https.get_ok(&url, &[]),
            self.https.get_ok(&signature_url, &[]),
        )?;
        let signature = String::from_utf8_lossy(&signature);
        let index = Arc::new(verify_index(source, &index, &signature, Timestamp::now())?);
        self.indexes
            .lock()
            .await
            .insert(name.into(), (Instant::now(), index.clone()));
        Ok(index)
    }

    /// The entry for `id` in a store, and the version asked for.
    pub async fn find(
        &self,
        store: &str,
        id: &str,
        version: &str,
    ) -> Result<(IndexEntry, IndexVersion), ServiceError> {
        let index = self.index(store).await?;
        let entry = index
            .extensions
            .iter()
            .find(|entry| entry.id == id)
            .ok_or_else(|| {
                ServiceError::new(
                    ErrorKind::NotFound,
                    format!("{store} has no extension {id}"),
                )
            })?;
        let found = entry.version(version).ok_or_else(|| {
            ServiceError::new(
                ErrorKind::NotFound,
                format!("{store} has no version {version} of {id}"),
            )
        })?;
        Ok((entry.clone(), found.clone()))
    }
}

/// Packages pulled before, kept on disk so they aren't pulled again: on a server, on a volume
/// that outlives the pod.
#[derive(Clone)]
pub struct Cache {
    directory: PathBuf,
}

impl Cache {
    pub fn new(directory: PathBuf) -> Self {
        Self { directory }
    }

    fn path(&self, id: &str, version: &str) -> Result<PathBuf, ServiceError> {
        let safe = |part: &str| {
            !part.is_empty()
                && !part.starts_with('.')
                && part.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b'+')
                })
        };
        if !Manifest::id_is_valid(id) || !safe(version) {
            return Err(ServiceError::new(
                ErrorKind::Invalid,
                format!("{id} {version} can't be kept"),
            ));
        }
        Ok(self.directory.join(id).join(version))
    }

    /// The package of a version, pulled unless it was before. Checks it all the way: the
    /// publisher's signature, the digest, and that its manifest is the one the store accepted.
    pub async fn ensure(
        &self,
        stores: &Stores,
        entry: &IndexEntry,
        version: &IndexVersion,
    ) -> Result<PathBuf, ServiceError> {
        verify_version(entry, version)?;
        let reference = oci::Reference::parse(&version.package)?;
        let path = self.path(&entry.id, &version.version)?;
        let kept = tokio::fs::read_to_string(path.join(DIGEST))
            .await
            .unwrap_or_default();
        if kept.trim() == reference.digest {
            return Ok(path);
        }
        log::info!(
            "pulling {} {} from {}",
            entry.id,
            version.version,
            version.package
        );
        let package = oci::pull(stores.https(), &reference).await?;
        let manifest = read_manifest(&package.manifest)?;
        if manifest != version.manifest {
            return Err(ServiceError::new(
                ErrorKind::Invalid,
                format!(
                    "The package of {} {} isn't the one the store accepted",
                    entry.id, version.version
                ),
            ));
        }
        // Written beside, then moved into place, so a half-written package is never loaded.
        let parent = path.parent().unwrap_or(&self.directory).to_path_buf();
        tokio::fs::create_dir_all(&parent).await.map_err(io)?;
        let incoming = parent.join(format!(
            ".incoming-{}-{}",
            version.version,
            std::process::id()
        ));
        let _ = tokio::fs::remove_dir_all(&incoming).await;
        tokio::fs::create_dir_all(&incoming).await.map_err(io)?;
        tokio::fs::write(incoming.join(COMPONENT), &package.component)
            .await
            .map_err(io)?;
        tokio::fs::write(incoming.join(MANIFEST), &package.manifest)
            .await
            .map_err(io)?;
        tokio::fs::write(incoming.join(DIGEST), &reference.digest)
            .await
            .map_err(io)?;
        let _ = tokio::fs::remove_dir_all(&path).await;
        tokio::fs::rename(&incoming, &path).await.map_err(io)?;
        Ok(path)
    }

    /// Removes every version kept but those in `keep`, by id.
    pub async fn prune(&self, keep: &HashMap<String, String>) {
        let Ok(mut ids) = tokio::fs::read_dir(&self.directory).await else {
            return;
        };
        while let Ok(Some(id)) = ids.next_entry().await {
            let name = id.file_name().to_string_lossy().into_owned();
            let Ok(mut versions) = tokio::fs::read_dir(id.path()).await else {
                continue;
            };
            while let Ok(Some(version)) = versions.next_entry().await {
                let version_name = version.file_name().to_string_lossy().into_owned();
                if keep.get(&name) != Some(&version_name) {
                    let _ = tokio::fs::remove_dir_all(version.path()).await;
                }
            }
        }
    }
}

/// Loads a package kept in `directory`, compiling it off the async threads.
pub async fn load(
    directory: &Path,
    config: serde_json::Value,
    limits: Limits,
) -> Result<Loaded, ServiceError> {
    let directory = directory.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let component = std::fs::read(directory.join(COMPONENT)).map_err(io)?;
        let manifest =
            read_manifest(&std::fs::read_to_string(directory.join(MANIFEST)).map_err(io)?)?;
        load_package(&component, manifest, config, limits)
    })
    .await
    .map_err(|error| ServiceError::new(ErrorKind::Other, error.to_string()))?
}

fn io(error: std::io::Error) -> ServiceError {
    ServiceError::new(
        ErrorKind::Other,
        format!("The extension can't be kept: {error}"),
    )
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use services_api::{Permissions, Rule};

    use super::*;

    /// Signs with ssh-keygen, as the store's workflow does.
    fn sign(key: &Path, namespace: &str, message: &[u8]) -> Option<String> {
        let file = key.with_extension("message");
        let signature = key.with_extension("message.sig");
        std::fs::write(&file, message).ok()?;
        // ssh-keygen asks before writing over a signature.
        let _ = std::fs::remove_file(&signature);
        let status = Command::new("ssh-keygen")
            .args(["-q", "-Y", "sign", "-n", namespace, "-f"])
            .arg(key)
            .arg(&file)
            .stdin(std::process::Stdio::null())
            .status()
            .ok()?;
        status
            .success()
            .then(|| std::fs::read_to_string(signature).ok())?
    }

    fn key(directory: &Path, name: &str) -> Option<(PathBuf, String)> {
        let path = directory.join(name);
        let status = Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(&path)
            .stdin(std::process::Stdio::null())
            .status()
            .ok()?;
        status.success().then_some(())?;
        let public = std::fs::read_to_string(path.with_extension("pub")).ok()?;
        Some((path, public))
    }

    fn manifest(privileged: bool) -> Manifest {
        Manifest {
            id: "nz.example.hello".into(),
            name: "Hello".into(),
            version: "1.0.0".into(),
            owner: "example".into(),
            permissions: Permissions {
                kubernetes: vec![Rule {
                    api_groups: vec!["".into()],
                    resources: vec!["pods".into()],
                    verbs: vec![if privileged { "*" } else { "get" }.into()],
                }],
                secrets: false,
                ..Permissions::default()
            },
            ..Manifest::default()
        }
    }

    const DIGEST: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn indexes_are_trusted_only_when_signed_and_fresh() {
        let directory = tempfile::tempdir().unwrap();
        let Some((store_key, public)) = key(directory.path(), "store") else {
            eprintln!("skipped: no ssh-keygen");
            return;
        };
        let source = StoreSource {
            name: "test".into(),
            url: "https://example.com/".into(),
            public_key: public,
        };
        let index = serde_json::to_vec(&serde_json::json!({
            "format": 1,
            "expires": "2030-01-01T00:00:00Z",
            "extensions": []
        }))
        .unwrap();
        let signature = sign(&store_key, STORE_NAMESPACE, &index).unwrap();
        let now: Timestamp = "2029-01-01T00:00:00Z".parse().unwrap();
        assert!(verify_index(&source, &index, &signature, now).is_ok());

        let later: Timestamp = "2031-01-01T00:00:00Z".parse().unwrap();
        assert_eq!(
            verify_index(&source, &index, &signature, later)
                .unwrap_err()
                .kind,
            ErrorKind::Forbidden
        );

        let mut changed = index.clone();
        changed[0] = b' ';
        assert!(verify_index(&source, &changed, &signature, now).is_err());

        // A package signature can't be passed off as the store's.
        let other = sign(&store_key, PACKAGE_NAMESPACE, &index).unwrap();
        assert!(verify_index(&source, &index, &other, now).is_err());
    }

    #[test]
    fn privileged_extensions_must_be_signed_by_their_publishers() {
        let directory = tempfile::tempdir().unwrap();
        let Some((publisher, public)) = key(directory.path(), "publisher") else {
            eprintln!("skipped: no ssh-keygen");
            return;
        };
        let package = format!("ghcr.io/example/hello@{DIGEST}");
        let entry = |public_key: Option<String>| IndexEntry {
            id: "nz.example.hello".into(),
            name: "Hello".into(),
            owner: "example".into(),
            description: String::new(),
            homepage: String::new(),
            keywords: Vec::new(),
            detect: Vec::new(),
            public_key,
            versions: Vec::new(),
        };
        let version = |privileged: bool, signature: Option<String>| IndexVersion {
            version: "1.0.0".into(),
            package: package.clone(),
            signature,
            manifest: manifest(privileged),
        };
        let signature = sign(&publisher, PACKAGE_NAMESPACE, DIGEST.as_bytes()).unwrap();
        let signed = entry(Some(public));
        assert!(verify_version(&signed, &version(true, Some(signature.clone()))).is_ok());
        assert!(
            verify_version(&signed, &version(false, None)).is_err(),
            "a signer always signs"
        );
        let unsigned = entry(None);
        assert!(verify_version(&unsigned, &version(false, None)).is_ok());
        assert!(verify_version(&unsigned, &version(true, None)).is_err());

        let wrong = sign(&publisher, PACKAGE_NAMESPACE, b"sha256:something-else").unwrap();
        assert!(verify_version(&signed, &version(false, Some(wrong))).is_err());
    }

    #[test]
    fn only_safe_names_are_kept() {
        let cache = Cache::new(PathBuf::from("/cache"));
        assert_eq!(
            cache.path("nz.example.hello", "1.0.0").unwrap(),
            PathBuf::from("/cache/nz.example.hello/1.0.0")
        );
        assert!(cache.path("nz.example.hello", "../x").is_err());
        assert!(cache.path("../etc", "1.0.0").is_err());
    }
}
