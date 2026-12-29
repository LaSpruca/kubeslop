//! Requests extensions make outside the cluster, to the hosts their manifests name. When asked,
//! they are signed with credentials the extension never sees: for Google, those of
//! `gke-gcloud-auth-plugin` where kubeconfig signs in with it, or the pod's Google service
//! account in a cluster.

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use http_body_util::BodyExt as _;
use kube::{Client, Config};
use kubeslop_extension::{HttpRequest, HttpResponse, Method};
use serde::Deserialize;
use services_api::{ErrorKind, GOOGLE, ServiceError};

use crate::cluster::{Cluster, connect, error};

/// The most of an answer an extension is given.
const LARGEST: usize = 16 << 20;
/// How long a request may take, answer and all.
const TIMEOUT: Duration = Duration::from_secs(30);
/// What every GKE node and pod can reach, which knows the project and cluster, and gives
/// tokens for the pod's Google service account.
const METADATA: &str = "http://metadata.google.internal";
pub const METADATA_HOST: &str = "metadata.google.internal";

/// Where a request goes, taken apart.
#[derive(Debug, PartialEq, Eq)]
pub struct Destination {
    /// Such as `https://monitoring.googleapis.com`.
    pub origin: String,
    pub host: String,
    /// The path, with its query.
    pub path: String,
}

impl Destination {
    pub fn parse(url: &str) -> Result<Self, ServiceError> {
        let invalid = || ServiceError::new(ErrorKind::Invalid, format!("{url:?} isn't a URL"));
        let uri: http::Uri = url.parse().map_err(|_| invalid())?;
        let scheme = uri.scheme_str().ok_or_else(invalid)?;
        if scheme != "https" && scheme != "http" {
            return Err(ServiceError::new(
                ErrorKind::Invalid,
                format!("Only http and https can be reached, not {scheme}"),
            ));
        }
        let authority = uri.authority().ok_or_else(invalid)?;
        if authority.as_str().contains('@') {
            return Err(invalid());
        }
        Ok(Self {
            origin: format!("{scheme}://{authority}"),
            host: authority.host().to_ascii_lowercase(),
            path: uri
                .path_and_query()
                .map_or("/", |path| path.as_str())
                .to_string(),
        })
    }

    /// Whether it asks the metadata server for a token, which is a credential in itself.
    pub fn is_token(&self) -> bool {
        self.host == METADATA_HOST && self.path.contains("/service-accounts/")
    }
}

/// Clients made for extensions' requests, by origin and credentials. Kept with the cluster,
/// whose credentials they are.
#[derive(Default)]
pub struct Clients(tokio::sync::Mutex<HashMap<(String, Option<String>), Made>>);

/// A client, and when its credentials run out if they do.
type Made = (Client, Option<Instant>);

/// Makes the request, as `cluster` signs in where it asks for credentials.
pub async fn fetch(cluster: &Cluster, request: HttpRequest) -> Result<HttpResponse, ServiceError> {
    let destination = Destination::parse(&request.url)?;
    let client = client(cluster, &destination.origin, request.credentials.as_deref()).await?;
    send(client, destination, request).await
}

/// Makes the request as nobody: for calls made before anybody is signed in.
pub async fn fetch_unsigned(request: HttpRequest) -> Result<HttpResponse, ServiceError> {
    if let Some(credentials) = &request.credentials {
        return Err(ServiceError::new(
            ErrorKind::Forbidden,
            format!("Nobody is signed in yet, so there are no {credentials} credentials"),
        ));
    }
    let destination = Destination::parse(&request.url)?;
    let client = connect(config(&destination.origin)?).await?;
    send(client, destination, request).await
}

async fn send(
    client: Client,
    destination: Destination,
    request: HttpRequest,
) -> Result<HttpResponse, ServiceError> {
    let method = match request.method {
        Method::Get => http::Method::GET,
        Method::Post => http::Method::POST,
        Method::Put => http::Method::PUT,
        Method::Patch => http::Method::PATCH,
        Method::Delete => http::Method::DELETE,
    };
    let mut builder = http::Request::builder()
        .method(method)
        .uri(&destination.path);
    for (name, value) in &request.headers {
        builder = builder.header(name, value);
    }
    let body = request.body.unwrap_or_default().into_bytes();
    let built = builder
        .body(kube::client::Body::from(body))
        .map_err(|cause| ServiceError::new(ErrorKind::Invalid, cause.to_string()))?;
    let answer = async {
        let response = client.send(built).await.map_err(|cause| error(&cause))?;
        let status = response.status().as_u16();
        let headers = response
            .headers()
            .iter()
            .map(|(name, value)| {
                (
                    name.to_string(),
                    String::from_utf8_lossy(value.as_bytes()).into_owned(),
                )
            })
            .collect();
        let body = http_body_util::Limited::new(response.into_body(), LARGEST)
            .collect()
            .await
            .map_err(|cause| {
                ServiceError::new(
                    ErrorKind::Other,
                    format!(
                        "{} answered with too much, or broke off: {cause}",
                        destination.host
                    ),
                )
            })?
            .to_bytes();
        Ok(HttpResponse {
            status,
            headers,
            body: String::from_utf8_lossy(&body).into_owned(),
        })
    };
    tokio::time::timeout(TIMEOUT, answer).await.map_err(|_| {
        ServiceError::new(
            ErrorKind::Disconnected,
            format!("{} took too long to answer", destination.host),
        )
    })?
}

/// A client for `origin`, made once, and again when its credentials run out.
async fn client(
    cluster: &Cluster,
    origin: &str,
    credentials: Option<&str>,
) -> Result<Client, ServiceError> {
    let clients = cluster.kept::<Clients>();
    let mut clients = clients.0.lock().await;
    let key = (origin.to_string(), credentials.map(str::to_string));
    if let Some((client, expires)) = clients.get(&key)
        && expires.is_none_or(|expires| Instant::now() < expires)
    {
        return Ok(client.clone());
    }
    let made: Made = match credentials {
        None => (connect(config(origin)?).await?, None),
        // The sign-in plugin keeps its own token fresh.
        Some(GOOGLE) if !cluster.in_cluster() => {
            let client = cluster.google_client(origin).await?.ok_or_else(|| {
                ServiceError::new(
                    ErrorKind::Forbidden,
                    "This context doesn't sign in to Google Cloud with gke-gcloud-auth-plugin",
                )
            })?;
            (client, None)
        }
        Some(GOOGLE) => {
            let (token, lasts) = metadata_token().await?;
            let mut config = config(origin)?;
            config.auth_info.token = Some(token.into());
            // A minute early, so it isn't used as it runs out.
            let expires = Instant::now() + lasts.saturating_sub(Duration::from_secs(60));
            (connect(config).await?, Some(expires))
        }
        Some(other) => {
            return Err(ServiceError::new(
                ErrorKind::Unsupported,
                format!("kubeslop has no credentials called {other}"),
            ));
        }
    };
    clients.insert(key, made.clone());
    Ok(made.0)
}

fn config(origin: &str) -> Result<Config, ServiceError> {
    let url = origin
        .parse()
        .map_err(|_| ServiceError::new(ErrorKind::Invalid, format!("{origin} isn't a URL")))?;
    let mut config = Config::new(url);
    // Names that don't resolve, such as the metadata server's outside Google Cloud, shouldn't
    // hold anything up.
    config.connect_timeout = Some(Duration::from_secs(3));
    config.read_timeout = Some(TIMEOUT);
    config.default_retry = false;
    Ok(config)
}

/// A token for the pod's Google service account, through Workload Identity, and how long it
/// lasts.
async fn metadata_token() -> Result<(String, Duration), ServiceError> {
    #[derive(Deserialize)]
    struct Token {
        access_token: String,
        expires_in: u64,
    }
    let unavailable =
        || ServiceError::new(ErrorKind::Forbidden, "No Google token is available here");
    let client = connect(config(METADATA)?)
        .await
        .map_err(|_| unavailable())?;
    let request = http::Request::get("/computeMetadata/v1/instance/service-accounts/default/token")
        .header("Metadata-Flavor", "Google")
        .body(Vec::new())
        .map_err(|_| unavailable())?;
    let text = client
        .request_text(request)
        .await
        .map_err(|_| unavailable())?;
    let token: Token = serde_json::from_str(&text).map_err(|_| unavailable())?;
    Ok((token.access_token, Duration::from_secs(token.expires_in)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destinations_are_taken_apart() {
        assert_eq!(
            Destination::parse("https://Monitoring.googleapis.com/v1/projects/a?b=c").unwrap(),
            Destination {
                origin: "https://Monitoring.googleapis.com".into(),
                host: "monitoring.googleapis.com".into(),
                path: "/v1/projects/a?b=c".into(),
            }
        );
        assert_eq!(
            Destination::parse("http://metadata.google.internal")
                .unwrap()
                .path,
            "/"
        );
        for refused in [
            "file:///etc/passwd",
            "monitoring.googleapis.com/v1",
            "https://user:secret@example.com/",
            "",
        ] {
            assert!(Destination::parse(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn asking_the_metadata_server_for_a_token_is_told_apart() {
        let token = "http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/token";
        assert!(Destination::parse(token).unwrap().is_token());
        let project = "http://metadata.google.internal/computeMetadata/v1/project/project-id";
        assert!(!Destination::parse(project).unwrap().is_token());
    }
}
