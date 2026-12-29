//! Serves the browser app and carries its requests to the backend over a WebSocket.

mod session;

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc, Weak,
        atomic::{AtomicU64, Ordering},
    },
};

use axum::{
    Extension, Router,
    extract::{Request, State, WebSocketUpgrade},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri, header},
    middleware::{self, Next},
    response::{Html, IntoResponse as _, Response},
    routing::get,
};
use base64::{Engine as _, prelude::BASE64_STANDARD as BASE64};
use parking_lot::Mutex;
use services::{Authenticator, Identity, kubeslop_extension::Verdict};
use services_api::{Services, ServicesHandle};
use tower_http::{services::ServeDir, set_header::SetResponseHeaderLayer};

/// Large enough for any object etcd accepts.
const LARGEST_MESSAGE: usize = 4 * 1024 * 1024;

/// How the server learns who is asking.
#[derive(Clone, Debug)]
pub enum SignIn {
    /// Everybody shares the server's own permissions.
    None,
    /// A proxy in front signs people in and names them in headers.
    Proxy {
        /// What the proxy sends as its password. Listening on loopback alone isn't enough to
        /// know it is the proxy: `kubectl port-forward` gets there too.
        secret: String,
        user: HeaderName,
        groups: HeaderName,
        prefix: String,
        /// The groups the server may act as; all of them when empty. The cluster refuses a request
        /// outright if it names one that isn't allowed, so the others are left out.
        allowed_groups: Vec<String>,
    },
    /// An installed extension checks every request, such as the token Cloudflare Access signs.
    /// Whatever it doesn't let in is refused, the page included.
    Extension {
        authenticator: Authenticator,
        prefix: String,
        allowed_groups: Vec<String>,
    },
}

/// Who an extension signed in, and until when, kept with the request.
#[derive(Clone, Debug)]
struct SignedIn {
    identity: Identity,
    /// Seconds since 1970.
    expires: Option<i64>,
}

pub type Connect = dyn Fn(Option<Identity>) -> ServicesHandle + Send + Sync;

pub struct Options {
    pub web: PathBuf,
    /// Host names the page may be opened under, without a port.
    pub hosts: Vec<String>,
    pub sign_in: SignIn,
    pub connect: Box<Connect>,
}

struct Server {
    options: Options,
    /// Shared between everyone with the same permissions, so that watches are too.
    open: Mutex<HashMap<Option<Identity>, Weak<dyn Services>>>,
    next_session: AtomicU64,
}

pub fn router(options: Options) -> Router {
    // Filenames don't change between versions, so browsers have to ask each time.
    let files = ServeDir::new(&options.web).precompressed_gzip();
    let header =
        |name, value| SetResponseHeaderLayer::overriding(name, HeaderValue::from_static(value));
    let policy = "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; \
                  style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; \
                  frame-ancestors 'none'; base-uri 'none'; form-action 'none'";
    let server = Server {
        options,
        open: Mutex::default(),
        next_session: AtomicU64::new(1),
    };
    let server = Arc::new(server);
    Router::new()
        .route("/api/connect", get(connect))
        .fallback_service(files)
        // Everything above; health checks come from the cluster, not through the sign-in.
        .layer(middleware::from_fn_with_state(server.clone(), sign_in))
        .route("/healthz", get(|| async { "ok" }))
        .layer(header(header::CACHE_CONTROL, "no-cache"))
        .layer(header(header::CONTENT_SECURITY_POLICY, policy))
        .layer(header(header::X_CONTENT_TYPE_OPTIONS, "nosniff"))
        .layer(header(header::REFERRER_POLICY, "no-referrer"))
        .with_state(server)
}

/// With an extension signing people in, lets through only the requests it signs somebody in
/// for, and says why it refused the others on a page of their own.
async fn sign_in(State(server): State<Arc<Server>>, mut request: Request, next: Next) -> Response {
    let SignIn::Extension {
        authenticator,
        prefix,
        allowed_groups,
    } = &server.options.sign_in
    else {
        return next.run(request).await;
    };
    let headers = request
        .headers()
        .iter()
        .filter_map(|(name, value)| Some((name.to_string(), value.to_str().ok()?.to_string())))
        .collect();
    let path = request.uri().path().to_string();
    let refuse = |status: StatusCode, reason: &str| {
        log::info!("refused {path}: {reason}");
        refusal(status, reason)
    };
    let signed_in = match authenticator.authenticate(headers).await {
        Ok(Verdict::SignedIn {
            user,
            groups,
            expires,
        }) => match impersonated(&user, groups, prefix, allowed_groups) {
            Ok(identity) => SignedIn { identity, expires },
            Err(reason) => return refuse(StatusCode::FORBIDDEN, reason),
        },
        Ok(Verdict::Unauthenticated { reason }) => {
            return refuse(StatusCode::UNAUTHORIZED, &reason);
        }
        Ok(Verdict::Forbidden { reason }) => return refuse(StatusCode::FORBIDDEN, &reason),
        Err(error) => {
            log::warn!("nobody can sign in: {}", error.message);
            return refusal(StatusCode::SERVICE_UNAVAILABLE, &error.message);
        }
    };
    request.extensions_mut().insert(signed_in);
    next.run(request).await
}

/// A page saying why a request was refused.
fn refusal(status: StatusCode, reason: &str) -> Response {
    let title = match status {
        StatusCode::UNAUTHORIZED => "You aren't signed in",
        StatusCode::FORBIDDEN => "You can't use kubeslop here",
        _ => "kubeslop can't sign anybody in right now",
    };
    let escaped: String = reason
        .chars()
        .map(|c| match c {
            '<' => "&lt;".to_string(),
            '>' => "&gt;".to_string(),
            '&' => "&amp;".to_string(),
            '"' => "&quot;".to_string(),
            '\'' => "&#39;".to_string(),
            c => c.to_string(),
        })
        .collect();
    let page = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width\"><title>{title}</title>\
         <style>body{{font-family:system-ui,sans-serif;max-width:36rem;margin:4rem auto;\
         padding:0 1rem;line-height:1.5}}</style></head>\
         <body><h1>{title}</h1><p>{escaped}</p></body></html>"
    );
    (status, Html(page)).into_response()
}

async fn connect(
    State(server): State<Arc<Server>>,
    signed_in: Option<Extension<SignedIn>>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    if let Err(reason) = check_origin(&headers, &server.options.hosts) {
        log::warn!("refused a connection: {reason}");
        return (StatusCode::FORBIDDEN, reason).into_response();
    }
    let (identity, expires) = match (&server.options.sign_in, signed_in) {
        (SignIn::Extension { .. }, Some(Extension(signed_in))) => {
            (Some(signed_in.identity), signed_in.expires)
        }
        // The layer in front refuses everything it doesn't sign in.
        (SignIn::Extension { .. }, None) => {
            return (StatusCode::UNAUTHORIZED, "nobody is signed in").into_response();
        }
        (sign_in, _) => match identify(&headers, sign_in) {
            Ok(identity) => (identity, None),
            Err(reason) => {
                log::warn!("refused a connection: {reason}");
                return (StatusCode::UNAUTHORIZED, reason).into_response();
            }
        },
    };
    if let Some(identity) = &identity {
        log::info!("{} connected", identity.user);
    }
    // What proves who they are runs out: the page connects again with whatever proves it next.
    let ends = expires.map(|expires| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs() as i64);
        tokio::time::Instant::now()
            + std::time::Duration::from_secs(expires.saturating_sub(now).max(0) as u64)
    });
    let services = server.services(identity);
    let session = server.next_session.fetch_add(1, Ordering::Relaxed);
    upgrade
        .max_message_size(LARGEST_MESSAGE)
        .on_upgrade(move |socket| session::run(socket, services, session, ends))
}

impl Server {
    fn services(&self, identity: Option<Identity>) -> ServicesHandle {
        let mut open = self.open.lock();
        open.retain(|_, services| services.strong_count() > 0);
        if let Some(services) = open.get(&identity).and_then(Weak::upgrade) {
            return services;
        }
        let services = (self.options.connect)(identity.clone());
        open.insert(identity, Arc::downgrade(&services));
        services
    }
}

fn host_name(authority: &str) -> &str {
    if let Some((address, _)) = authority
        .strip_prefix('[')
        .and_then(|rest| rest.split_once(']'))
    {
        return address;
    }
    authority
        .split_once(':')
        .map_or(authority, |(host, _)| host)
}

/// Browsers let any page open a WebSocket to any host, so the server has to tell its own page
/// from others. Knowing its names also stops sites that point their own name at this address.
fn check_origin(headers: &HeaderMap, hosts: &[String]) -> Result<(), &'static str> {
    let text = |name| {
        headers
            .get(name)
            .and_then(|value: &HeaderValue| value.to_str().ok())
    };
    let host = text(header::HOST).ok_or("the request names no host")?;
    if !hosts
        .iter()
        .any(|known| known.eq_ignore_ascii_case(host_name(host)))
    {
        return Err("this host name isn't allowed; add it with --host");
    }
    let origin = text(header::ORIGIN).and_then(|origin| origin.parse::<Uri>().ok());
    match origin.as_ref().and_then(|origin| origin.authority()) {
        Some(origin) if origin.as_str().eq_ignore_ascii_case(host) => Ok(()),
        _ => Err("the request came from another site"),
    }
}

fn is_from_proxy(headers: &HeaderMap, secret: &str) -> bool {
    let password = || {
        let sent = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
        let decoded = BASE64.decode(sent.strip_prefix("Basic ")?).ok()?;
        let colon = decoded.iter().position(|byte| *byte == b':')?;
        Some(decoded[colon + 1..].to_vec())
    };
    // Compared in full, so that the time it takes says nothing about where it differs.
    password().is_some_and(|password| {
        !secret.is_empty()
            && password.len() == secret.len()
            && password
                .iter()
                .zip(secret.bytes())
                .fold(0, |different, (a, b)| different | (a ^ b))
                == 0
    })
}

fn identify(headers: &HeaderMap, sign_in: &SignIn) -> Result<Option<Identity>, &'static str> {
    let SignIn::Proxy {
        secret,
        user,
        groups,
        prefix,
        allowed_groups,
    } = sign_in
    else {
        // Signed in by an extension: the layer in front decided.
        return match sign_in {
            SignIn::Extension { .. } => Err("nobody is signed in"),
            _ => Ok(None),
        };
    };
    if !is_from_proxy(headers, secret) {
        return Err("the request did not come through the sign-in proxy");
    }
    let mut users = headers.get_all(user).iter();
    let name = users
        .next()
        .and_then(|user| user.to_str().ok())
        .unwrap_or_default()
        .trim();
    if name.is_empty() || users.next().is_some() {
        return Err("nobody is signed in");
    }
    let groups = headers
        .get_all(groups)
        .iter()
        .filter_map(|groups| groups.to_str().ok())
        .flat_map(|groups| groups.split(','))
        .map(String::from)
        .collect();
    impersonated(name, groups, prefix, allowed_groups).map(Some)
}

/// Who the server acts as for somebody signed in: their names with the prefix, leaving out the
/// groups it may not act as.
fn impersonated(
    user: &str,
    groups: Vec<String>,
    prefix: &str,
    allowed_groups: &[String],
) -> Result<Identity, &'static str> {
    let user = user.trim();
    if user.is_empty() {
        return Err("nobody is signed in");
    }
    let user = format!("{prefix}{user}");
    // These are the cluster's own, such as system:masters, and never come from a sign-in.
    if user.starts_with("system:") {
        return Err("that user is reserved");
    }
    let mut groups: Vec<String> = groups
        .iter()
        .map(|group| group.trim())
        .filter(|group| !group.is_empty())
        .map(|group| format!("{prefix}{group}"))
        .filter(|group| !group.starts_with("system:"))
        .filter(|group| allowed_groups.is_empty() || allowed_groups.contains(group))
        .collect();
    groups.sort();
    groups.dedup();
    Ok(Identity { user, groups })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        pairs
            .iter()
            .map(|(name, value)| {
                (
                    HeaderName::from_static(name),
                    HeaderValue::from_static(value),
                )
            })
            .collect()
    }

    #[test]
    fn only_its_own_page_may_connect() {
        let hosts = ["localhost".to_string(), "::1".to_string()];
        let check =
            |host, origin| check_origin(&headers(&[("host", host), ("origin", origin)]), &hosts);
        assert!(check("localhost:8080", "http://localhost:8080").is_ok());
        assert!(check("[::1]:8080", "http://[::1]:8080").is_ok());
        assert!(check("localhost:8080", "http://localhost:9999").is_err());
        assert!(check("localhost:8080", "https://evil.example").is_err());
        assert!(check("localhost:8080", "null").is_err());
        // A site that resolves its own name to this machine.
        assert!(check("evil.example:8080", "http://evil.example:8080").is_err());
        assert!(check_origin(&headers(&[("host", "localhost")]), &hosts).is_err());
    }

    #[test]
    fn takes_identities_from_the_proxy_only() {
        let claims = headers(&[
            ("x-forwarded-email", "ana@example.com"),
            ("authorization", "Basic YW5hOm9wZW4gc2VzYW1l"),
            ("x-forwarded-groups", "devs, system:masters,devs,others"),
        ]);
        assert_eq!(identify(&claims, &SignIn::None), Ok(None));
        let proxy = SignIn::Proxy {
            secret: "open sesame".into(),
            user: HeaderName::from_static("x-forwarded-email"),
            groups: HeaderName::from_static("x-forwarded-groups"),
            prefix: String::new(),
            allowed_groups: vec!["devs".into()],
        };
        let expected = Identity {
            user: "ana@example.com".into(),
            groups: vec!["devs".into()],
        };
        assert_eq!(identify(&claims, &proxy), Ok(Some(expected)));
        assert!(identify(&HeaderMap::new(), &proxy).is_err());
        for forged in ["Basic YW5hOm9wZW4gc2VzYW1m", "Basic YW5hOg==", "Bearer x"] {
            let mut claims = claims.clone();
            claims.insert("authorization", HeaderValue::from_static(forged));
            assert!(identify(&claims, &proxy).is_err(), "{forged}");
        }
        assert!(
            identify(
                &headers(&[
                    ("x-forwarded-email", "system:admin"),
                    ("authorization", "Basic YW5hOm9wZW4gc2VzYW1l")
                ]),
                &proxy
            )
            .is_err()
        );
    }
}
