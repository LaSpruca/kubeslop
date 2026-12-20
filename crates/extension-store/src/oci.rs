//! Pulls packages from OCI registries such as ghcr.io, anonymously and only by digest. Every
//! byte is checked against the digest it was asked for, so a registry can't swap what it serves.

use http::{StatusCode, header};
use serde::Deserialize;
use services_api::{
    ErrorKind, ServiceError,
    store::{COMPONENT_MEDIA_TYPE, MANIFEST_MEDIA_TYPE},
};
use sha2::{Digest as _, Sha256};

use crate::https::Https;

const MANIFEST_TYPES: &str = "application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json";

/// `registry/repository@sha256:…`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reference {
    pub registry: String,
    pub repository: String,
    pub digest: String,
}

impl Reference {
    pub fn parse(text: &str) -> Result<Self, ServiceError> {
        let invalid = || {
            ServiceError::new(
                ErrorKind::Invalid,
                format!("{text:?} isn't a package pinned to its digest, as registry/name@sha256:…"),
            )
        };
        let (name, digest) = text.split_once('@').ok_or_else(invalid)?;
        let hex = digest.strip_prefix("sha256:").ok_or_else(invalid)?;
        if hex.len() != 64
            || !hex
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        {
            return Err(invalid());
        }
        let (registry, repository) = name.split_once('/').ok_or_else(invalid)?;
        if !registry.contains(['.', ':']) || repository.is_empty() {
            return Err(invalid());
        }
        let fine = |part: &str| {
            !part.is_empty()
                && part.bytes().all(|byte| {
                    byte.is_ascii_lowercase()
                        || byte.is_ascii_digit()
                        || matches!(byte, b'.' | b'_' | b'-' | b'/' | b':')
                })
        };
        if !fine(registry) || !fine(repository) {
            return Err(invalid());
        }
        Ok(Self {
            registry: registry.into(),
            repository: repository.into(),
            digest: digest.into(),
        })
    }
}

/// What a package holds.
#[derive(Clone, Debug)]
pub struct Package {
    pub component: Vec<u8>,
    pub manifest: String,
}

#[derive(Deserialize)]
struct ImageManifest {
    layers: Vec<Descriptor>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Descriptor {
    media_type: String,
    digest: String,
}

pub fn sha256(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}

pub async fn pull(https: &Https, reference: &Reference) -> Result<Package, ServiceError> {
    let base = format!("https://{}/v2/{}", reference.registry, reference.repository);
    let mut headers = vec![(header::ACCEPT, MANIFEST_TYPES.to_string())];
    let url = format!("{base}/manifests/{}", reference.digest);
    let mut answer = https.get(&url, &headers).await?;
    if answer.status == StatusCode::UNAUTHORIZED {
        let challenge = answer
            .headers
            .get(header::WWW_AUTHENTICATE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let token = token(https, &challenge, &reference.repository).await?;
        headers.push((header::AUTHORIZATION, format!("Bearer {token}")));
        answer = https.get(&url, &headers).await?;
    }
    if !answer.status.is_success() {
        return Err(ServiceError::new(
            ErrorKind::NotFound,
            format!(
                "{} answered {} for the package",
                reference.registry, answer.status
            ),
        ));
    }
    check(&answer.body, &reference.digest, "package")?;
    let manifest: ImageManifest = serde_json::from_slice(&answer.body).map_err(|error| {
        ServiceError::new(
            ErrorKind::Invalid,
            format!("The package can't be read: {error}"),
        )
    })?;
    let layer = |media_type: &str| {
        let mut found = manifest
            .layers
            .iter()
            .filter(|layer| layer.media_type == media_type);
        match (found.next(), found.next()) {
            (Some(layer), None) => Ok(layer.digest.clone()),
            _ => Err(ServiceError::new(
                ErrorKind::Invalid,
                format!("The package needs exactly one {media_type} layer"),
            )),
        }
    };
    let (component, manifest_layer) = (layer(COMPONENT_MEDIA_TYPE)?, layer(MANIFEST_MEDIA_TYPE)?);
    headers.retain(|(name, _)| name != header::ACCEPT);
    let blob = |digest: String| {
        let (headers, base) = (headers.clone(), base.clone());
        async move {
            let body = https
                .get_ok(&format!("{base}/blobs/{digest}"), &headers)
                .await?;
            check(&body, &digest, "layer")?;
            Ok::<_, ServiceError>(body)
        }
    };
    let (component, manifest) = futures::try_join!(blob(component), blob(manifest_layer))?;
    Ok(Package {
        component: component.to_vec(),
        manifest: String::from_utf8(manifest.to_vec()).map_err(|_| {
            ServiceError::new(ErrorKind::Invalid, "The package's manifest isn't text")
        })?,
    })
}

fn check(bytes: &[u8], digest: &str, what: &str) -> Result<(), ServiceError> {
    match sha256(bytes) == digest {
        true => Ok(()),
        false => Err(ServiceError::new(
            ErrorKind::Invalid,
            format!("The {what} isn't what its digest says: it may have been tampered with"),
        )),
    }
}

/// An anonymous token for pulling, from the server a registry's challenge names.
async fn token(https: &Https, challenge: &str, repository: &str) -> Result<String, ServiceError> {
    let fields = challenge
        .strip_prefix("Bearer ")
        .map(parse_challenge)
        .unwrap_or_default();
    let field = |name: &str| {
        fields
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    };
    let realm = field("realm").ok_or_else(|| {
        ServiceError::new(
            ErrorKind::Forbidden,
            "The registry wants a sign-in kubeslop can't give",
        )
    })?;
    let scope =
        field("scope").map_or_else(|| format!("repository:{repository}:pull"), str::to_owned);
    let mut url = format!("{realm}?scope={}", encode(&scope));
    if let Some(service) = field("service") {
        url.push_str(&format!("&service={}", encode(service)));
    }
    #[derive(Deserialize)]
    struct Token {
        token: Option<String>,
        access_token: Option<String>,
    }
    let body = https.get_ok(&url, &[]).await?;
    let token: Token = serde_json::from_slice(&body)
        .map_err(|_| ServiceError::new(ErrorKind::Forbidden, "The registry gave no token"))?;
    token
        .token
        .or(token.access_token)
        .ok_or_else(|| ServiceError::new(ErrorKind::Forbidden, "The registry gave no token"))
}

/// `realm="…",service="…"` as pairs.
fn parse_challenge(text: &str) -> Vec<(String, String)> {
    let mut fields = Vec::new();
    let mut rest = text.trim();
    while let Some((key, after)) = rest.split_once('=') {
        let key = key.trim().trim_start_matches(',').trim().to_string();
        let (value, after) = match after.strip_prefix('"') {
            Some(quoted) => match quoted.split_once('"') {
                Some((value, after)) => (value.to_string(), after),
                None => (quoted.to_string(), ""),
            },
            None => match after.split_once(',') {
                Some((value, after)) => (value.to_string(), after),
                None => (after.to_string(), ""),
            },
        };
        fields.push((key, value));
        rest = after.trim_start_matches(',').trim();
    }
    fields
}

fn encode(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (byte as char).to_string()
            }
            byte => format!("%{byte:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIGEST: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn packages_are_named_by_digest_only() {
        let reference =
            Reference::parse(&format!("ghcr.io/laspruca/kubeslop-argocd@{DIGEST}")).unwrap();
        assert_eq!(reference.registry, "ghcr.io");
        assert_eq!(reference.repository, "laspruca/kubeslop-argocd");
        for text in [
            "ghcr.io/laspruca/kubeslop-argocd:0.1.0".to_string(),
            format!("laspruca/kubeslop-argocd@{DIGEST}"),
            format!("ghcr.io/x@sha256:{}", "A".repeat(64)),
            "ghcr.io/x@sha256:00".to_string(),
        ] {
            assert!(Reference::parse(&text).is_err(), "{text}");
        }
    }

    #[test]
    fn challenges_are_read() {
        let fields = parse_challenge(
            r#"realm="https://ghcr.io/token",service="ghcr.io",scope="repository:a/b:pull""#,
        );
        assert_eq!(
            fields,
            [
                ("realm".to_string(), "https://ghcr.io/token".to_string()),
                ("service".to_string(), "ghcr.io".to_string()),
                ("scope".to_string(), "repository:a/b:pull".to_string()),
            ]
        );
        assert_eq!(encode("repository:a/b:pull"), "repository%3Aa%2Fb%3Apull");
    }

    #[test]
    fn digests_are_checked() {
        assert!(check(b"hello", &sha256(b"hello"), "layer").is_ok());
        assert!(check(b"hellO", &sha256(b"hello"), "layer").is_err());
    }
}
