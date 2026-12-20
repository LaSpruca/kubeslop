//! Just enough of an HTTPS client to read a store and pull packages: GETs, with redirects
//! followed and public certificate authorities trusted.

use std::time::Duration;

use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Request, StatusCode, Uri, header};
use http_body_util::{BodyExt as _, Empty, Limited};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::TokioExecutor,
};
use services_api::{ErrorKind, ServiceError};

/// Larger answers are refused: no index or package needs more.
const MOST: usize = 64 << 20;
const REDIRECTS: usize = 5;
const TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub struct Https {
    client: Client<HttpsConnector<HttpConnector>, Empty<Bytes>>,
}

pub struct Answer {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
}

impl Https {
    pub fn new() -> Result<Self, ServiceError> {
        // ring, as kube's client uses: aws-lc would need a C toolchain to build.
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let connector = HttpsConnectorBuilder::new()
            .with_provider_and_webpki_roots(provider)
            .map_err(|error| ServiceError::new(ErrorKind::Other, error.to_string()))?
            .https_only()
            .enable_http1()
            .build();
        Ok(Self {
            client: Client::builder(TokioExecutor::new()).build(connector),
        })
    }

    /// GETs `url`, following redirects. Headers go only to the first host: a registry's token
    /// isn't sent on to wherever it keeps its blobs.
    pub async fn get(
        &self,
        url: &str,
        headers: &[(header::HeaderName, String)],
    ) -> Result<Answer, ServiceError> {
        let mut url: Uri = url
            .parse()
            .map_err(|_| invalid(format!("{url} isn't a URL")))?;
        let first_host = url.host().map(str::to_owned);
        for _ in 0..=REDIRECTS {
            let mut request = Request::get(url.clone());
            if url.host().map(str::to_owned) == first_host {
                for (name, value) in headers {
                    let value =
                        HeaderValue::from_str(value).map_err(|_| invalid("a bad header".into()))?;
                    request = request.header(name, value);
                }
            }
            request = request.header(
                header::USER_AGENT,
                concat!("kubeslop/", env!("CARGO_PKG_VERSION")),
            );
            let request = request
                .body(Empty::new())
                .map_err(|error| invalid(error.to_string()))?;
            let response = tokio::time::timeout(TIMEOUT, self.client.request(request))
                .await
                .map_err(|_| unreachable_error(&url, "it took too long"))?
                .map_err(|error| unreachable_error(&url, &error.to_string()))?;
            let status = response.status();
            if status.is_redirection() {
                let location = response
                    .headers()
                    .get(header::LOCATION)
                    .and_then(|location| location.to_str().ok())
                    .ok_or_else(|| unreachable_error(&url, "it redirected nowhere"))?;
                url = join(&url, location)?;
                continue;
            }
            let headers = response.headers().clone();
            let body = Limited::new(response.into_body(), MOST)
                .collect()
                .await
                .map_err(|error| unreachable_error(&url, &error.to_string()))?
                .to_bytes();
            return Ok(Answer {
                status,
                headers,
                body,
            });
        }
        Err(unreachable_error(&url, "it redirected too many times"))
    }

    /// GETs `url`, and fails unless the answer is a success.
    pub async fn get_ok(
        &self,
        url: &str,
        headers: &[(header::HeaderName, String)],
    ) -> Result<Bytes, ServiceError> {
        let answer = self.get(url, headers).await?;
        match answer.status {
            status if status.is_success() => Ok(answer.body),
            StatusCode::NOT_FOUND => Err(ServiceError::new(
                ErrorKind::NotFound,
                format!("{url} isn't there"),
            )),
            status => Err(ServiceError::new(
                ErrorKind::Disconnected,
                format!("{url} answered {status}"),
            )),
        }
    }
}

/// Where a redirect points, which may be relative to where it came from.
fn join(base: &Uri, location: &str) -> Result<Uri, ServiceError> {
    if let Ok(uri) = location.parse::<Uri>()
        && uri.scheme().is_some()
    {
        return Ok(uri);
    }
    let authority = base.authority().ok_or_else(|| invalid("no host".into()))?;
    let path = match location.starts_with('/') {
        true => location.to_string(),
        false => {
            let directory = base
                .path()
                .rsplit_once('/')
                .map_or("", |(directory, _)| directory);
            format!("{directory}/{location}")
        }
    };
    format!("https://{authority}{path}")
        .parse()
        .map_err(|_| invalid(format!("{location} isn't a URL")))
}

fn invalid(message: String) -> ServiceError {
    ServiceError::new(ErrorKind::Invalid, message)
}

fn unreachable_error(url: &Uri, why: &str) -> ServiceError {
    ServiceError::new(
        ErrorKind::Disconnected,
        format!(
            "{} can't be reached: {why}",
            url.host().unwrap_or("The store")
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirects_are_followed_wherever_they_point() {
        let base: Uri = "https://ghcr.io/v2/a/b/blobs/sha256:1".parse().unwrap();
        assert_eq!(
            join(&base, "https://pkg.example.com/x?y=1")
                .unwrap()
                .to_string(),
            "https://pkg.example.com/x?y=1"
        );
        assert_eq!(
            join(&base, "/v2/c").unwrap().to_string(),
            "https://ghcr.io/v2/c"
        );
        assert_eq!(
            join(&base, "other").unwrap().to_string(),
            "https://ghcr.io/v2/a/b/blobs/other"
        );
    }
}
