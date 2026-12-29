//! Signs people in to a kubeslop server with Cloudflare Access.
//!
//! Access adds a token it signed to every request it lets through, in the
//! `Cf-Access-Jwt-Assertion` header and the `CF_Authorization` cookie. This checks it as
//! Cloudflare says to: an RS256 signature by one of the keys your team publishes at
//! `https://<team>.cloudflareaccess.com/cdn-cgi/access/certs`, issued by that team, for your
//! application's AUD tag, and not run out. Whoever it names is who the server acts as, so the
//! cluster's role bindings decide what they may do; the settings can also let in only some
//! people.
//!
//! Checking the token is what matters: anything that reaches the server without going through
//! Access, such as another pod or a port-forward, has no token Access signed.
//!
//! Settings:
//!
//! ```json
//! {
//!   "teamDomain": "your-team.cloudflareaccess.com",
//!   "audience": "the application's AUD tag",
//!   "allowedEmails": ["you@example.com", "@example.com"],
//!   "allowedGroups": ["admin"],
//!   "groupsClaim": "custom.groups"
//! }
//! ```
//!
//! `audience` may be a list. With neither `allowedEmails` nor `allowedGroups`, everybody Access
//! lets through is let in; an entry of `allowedEmails` starting with `@` lets in a whole domain.
//! `groupsClaim` is where the token keeps groups, as a path of names; by default
//! `custom.groups`, where custom OIDC claims put them, then `groups`.

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD as BASE64};
use kubeslop_extension::{
    ActionResult, AuthenticateAnswer, AuthenticateRequest, AuthenticatorContribution, Contribution,
    Error, ErrorKind, Extension, ExtensionInfo, Host, HttpRequest, Level, Target, UiNode, Value,
    Verdict, json, serde_json, unknown,
};
use rsa::{
    BigUint, RsaPublicKey,
    pkcs1v15::{Signature, VerifyingKey},
    signature::Verifier as _,
};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

pub const ID: &str = "nz.laspruca.kubeslop.cloudflare-access";
/// Where Access puts the token for the application behind it.
pub const HEADER: &str = "cf-access-jwt-assertion";
/// The same token, as the browser holds it.
pub const COOKIE: &str = "CF_Authorization";
/// How far clocks may disagree, in seconds.
pub const LEEWAY: i64 = 60;
/// Keys are fetched again after this many seconds, to drop those Access no longer uses.
pub const KEYS_LAST: i64 = 24 * 60 * 60;
/// A token signed by a key that isn't known fetches the keys again, but not more often than
/// this many seconds, so that made-up tokens can't keep the server fetching.
pub const REFETCH_AFTER: i64 = 60;

#[derive(Default)]
pub struct CloudflareAccess;

impl Extension for CloudflareAccess {
    fn info(&self) -> ExtensionInfo {
        ExtensionInfo {
            id: ID.into(),
            name: "Cloudflare Access".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            contributions: vec![Contribution::Authenticator(AuthenticatorContribution {
                name: "Cloudflare Access".into(),
            })],
        }
    }

    fn render(&self, _: &dyn Host, _: &Target, view: &str, _: &Value) -> Result<UiNode, Error> {
        Err(unknown("view", view))
    }

    fn invoke(
        &self,
        _: &dyn Host,
        _: &Target,
        action: &str,
        _: &Value,
    ) -> Result<ActionResult, Error> {
        Err(unknown("action", action))
    }

    fn authenticate(
        &self,
        host: &dyn Host,
        request: &AuthenticateRequest,
    ) -> Result<AuthenticateAnswer, Error> {
        let config: Config = serde_json::from_value(host.config()).map_err(|error| {
            Error::new(
                ErrorKind::Invalid,
                format!("The Cloudflare Access settings can't be read: {error}"),
            )
        })?;
        authenticate(host, &config, request, now())
    }
}

/// The settings, as the server's values give them.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    /// Such as `your-team.cloudflareaccess.com`, with or without `https://`.
    pub team_domain: String,
    /// The application's AUD tag, or several.
    pub audience: OneOrMore,
    #[serde(default)]
    pub allowed_emails: Vec<String>,
    #[serde(default)]
    pub allowed_groups: Vec<String>,
    #[serde(default)]
    pub groups_claim: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum OneOrMore {
    One(String),
    More(Vec<String>),
}

impl Default for OneOrMore {
    fn default() -> Self {
        Self::More(Vec::new())
    }
}

impl OneOrMore {
    fn all(&self) -> Vec<&str> {
        match self {
            Self::One(one) => vec![one.as_str()],
            Self::More(more) => more.iter().map(String::as_str).collect(),
        }
    }
}

impl Config {
    /// The team's address, `https://your-team.cloudflareaccess.com`, which tokens name as their
    /// issuer.
    pub fn issuer(&self) -> Result<String, Error> {
        let domain = self.team_domain.trim();
        let domain = domain
            .strip_prefix("https://")
            .unwrap_or(domain)
            .trim_end_matches('/')
            .to_ascii_lowercase();
        let valid = !domain.is_empty()
            && domain.contains('.')
            && domain
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'.');
        if !valid {
            return Err(Error::new(
                ErrorKind::Invalid,
                "Set teamDomain to your Cloudflare team's domain, such as your-team.cloudflareaccess.com",
            ));
        }
        Ok(format!("https://{domain}"))
    }

    fn audiences(&self) -> Result<Vec<&str>, Error> {
        let audiences: Vec<&str> = self
            .audience
            .all()
            .into_iter()
            .map(str::trim)
            .filter(|audience| !audience.is_empty())
            .collect();
        if audiences.is_empty() {
            return Err(Error::new(
                ErrorKind::Invalid,
                "Set audience to the Access application's AUD tag",
            ));
        }
        Ok(audiences)
    }

    /// Whether the settings let in somebody Access let through.
    fn lets_in(&self, email: &str, groups: &[String]) -> bool {
        if self.allowed_emails.is_empty() && self.allowed_groups.is_empty() {
            return true;
        }
        let email = email.to_ascii_lowercase();
        self.allowed_emails.iter().any(|allowed| {
            let allowed = allowed.trim().to_ascii_lowercase();
            match allowed.starts_with('@') {
                true => email.ends_with(&allowed),
                false => email == allowed,
            }
        }) || groups
            .iter()
            .any(|group| self.allowed_groups.contains(group))
    }
}

/// One of the keys Access signs tokens with.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Key {
    pub kid: String,
    /// The modulus and exponent, as base64url.
    pub n: String,
    pub e: String,
}

/// The team's keys, kept by the server between requests.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Keys {
    /// Whose keys they are.
    pub issuer: String,
    /// When they were fetched, in seconds since 1970.
    pub fetched: i64,
    pub keys: Vec<Key>,
}

impl Keys {
    fn find(&self, kid: &str) -> Option<&Key> {
        self.keys.iter().find(|key| key.kid == kid)
    }
}

/// Who a token names, once it checks out.
#[derive(Clone, Debug, PartialEq)]
pub struct Claims {
    pub user: String,
    pub groups: Vec<String>,
    pub expires: i64,
}

/// Why a token doesn't check out.
#[derive(Clone, Debug, PartialEq)]
pub enum Refusal {
    /// The token isn't one this team signed for this application, or ran out.
    Untrusted(String),
    /// Signed by a key that isn't among those known.
    UnknownKey(String),
}

/// What a token's header says.
#[derive(Deserialize)]
struct Header {
    alg: String,
    #[serde(default)]
    kid: Option<String>,
}

/// Checks a token against the team's keys, at `now`, in seconds since 1970.
pub fn verify(token: &str, config: &Config, keys: &Keys, now: i64) -> Result<Claims, Refusal> {
    let untrusted = |why: &str| Refusal::Untrusted(why.to_string());
    let issuer = config
        .issuer()
        .map_err(|error| Refusal::Untrusted(error.message))?;
    let audiences = config
        .audiences()
        .map_err(|error| Refusal::Untrusted(error.message))?;
    let mut parts = token.trim().split('.');
    let (Some(header), Some(payload), Some(signature), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(untrusted("The Cloudflare Access token isn't a JWT"));
    };
    let decode = |part: &str| {
        BASE64
            .decode(part)
            .map_err(|_| untrusted("The Cloudflare Access token isn't a JWT"))
    };
    let parsed: Header = serde_json::from_slice(&decode(header)?)
        .map_err(|_| untrusted("The Cloudflare Access token's header can't be read"))?;
    // Only what Access signs with: "none" and keyed hashes would let anybody make a token.
    if parsed.alg != "RS256" {
        return Err(untrusted(
            "The Cloudflare Access token isn't signed with RS256",
        ));
    }
    let kid = parsed
        .kid
        .ok_or_else(|| untrusted("The Cloudflare Access token doesn't say which key signed it"))?;
    let key = keys
        .find(&kid)
        .ok_or_else(|| Refusal::UnknownKey(kid.clone()))?;
    let public = public_key(key)
        .map_err(|_| untrusted("A key Cloudflare Access published can't be read"))?;
    let signature = Signature::try_from(decode(signature)?.as_slice())
        .map_err(|_| untrusted("The Cloudflare Access token's signature can't be read"))?;
    let signed = &token.trim()[..header.len() + 1 + payload.len()];
    VerifyingKey::<Sha256>::new(public)
        .verify(signed.as_bytes(), &signature)
        .map_err(|_| untrusted("The Cloudflare Access token's signature is wrong"))?;

    // Only now is anything in it believed.
    let claims: Value = serde_json::from_slice(&decode(payload)?)
        .map_err(|_| untrusted("The Cloudflare Access token can't be read"))?;
    if claims["iss"].as_str() != Some(issuer.as_str()) {
        return Err(untrusted(
            "The Cloudflare Access token was issued by another team",
        ));
    }
    let named = match &claims["aud"] {
        Value::String(audience) => vec![audience.as_str()],
        Value::Array(list) => list.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    if !named.iter().any(|audience| audiences.contains(audience)) {
        return Err(untrusted(
            "The Cloudflare Access token is for another application",
        ));
    }
    let expires = claims["exp"]
        .as_i64()
        .ok_or_else(|| untrusted("The Cloudflare Access token doesn't say when it runs out"))?;
    if now > expires + LEEWAY {
        return Err(untrusted("The Cloudflare Access token has run out"));
    }
    if claims["nbf"].as_i64().is_some_and(|nbf| now + LEEWAY < nbf) {
        return Err(untrusted("The Cloudflare Access token isn't valid yet"));
    }
    // People have an email; service tokens have only their client id.
    let user = [&claims["email"], &claims["common_name"]]
        .into_iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .find(|user| !user.is_empty())
        .ok_or_else(|| untrusted("The Cloudflare Access token doesn't say who it is for"))?
        .to_string();
    let groups = groups(&claims, config.groups_claim.as_deref());
    Ok(Claims {
        user,
        groups,
        expires,
    })
}

/// The groups a token names, from `claim`, a path such as `custom.groups`.
fn groups(claims: &Value, claim: Option<&str>) -> Vec<String> {
    let at = |path: &str| {
        path.split('.')
            .try_fold(claims, |value, name| value.get(name))
            .and_then(Value::as_array)
    };
    let found = match claim {
        Some(claim) => at(claim),
        None => at("custom.groups").or_else(|| at("groups")),
    };
    found
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(String::from)
        .collect()
}

fn public_key(key: &Key) -> Result<RsaPublicKey, ()> {
    let n = BASE64.decode(&key.n).map_err(|_| ())?;
    let e = BASE64.decode(&key.e).map_err(|_| ())?;
    RsaPublicKey::new(BigUint::from_bytes_be(&n), BigUint::from_bytes_be(&e)).map_err(|_| ())
}

/// The keys at `https://<team>/cdn-cgi/access/certs`.
pub fn fetch_keys(host: &dyn Host, issuer: &str, now: i64) -> Result<Keys, Error> {
    #[derive(Deserialize)]
    struct Published {
        keys: Vec<PublishedKey>,
    }
    #[derive(Deserialize)]
    struct PublishedKey {
        kid: Option<String>,
        kty: String,
        n: Option<String>,
        e: Option<String>,
    }
    let url = format!("{issuer}/cdn-cgi/access/certs");
    let response = host.fetch(HttpRequest::get(&url).header("accept", "application/json"))?;
    if !response.ok() {
        return Err(Error::new(
            ErrorKind::Disconnected,
            format!("{url} answered {}", response.status),
        ));
    }
    let published: Published = serde_json::from_str(&response.body).map_err(|error| {
        Error::new(
            ErrorKind::Invalid,
            format!("The keys at {url} can't be read: {error}"),
        )
    })?;
    let keys = published
        .keys
        .into_iter()
        .filter(|key| key.kty == "RSA")
        .filter_map(|key| {
            Some(Key {
                kid: key.kid?,
                n: key.n?,
                e: key.e?,
            })
        })
        .collect();
    Ok(Keys {
        issuer: issuer.to_string(),
        fetched: now,
        keys,
    })
}

/// Says who sent `request`, fetching the team's keys when those kept won't do.
pub fn authenticate(
    host: &dyn Host,
    config: &Config,
    request: &AuthenticateRequest,
    now: i64,
) -> Result<AuthenticateAnswer, Error> {
    let issuer = config.issuer()?;
    config.audiences()?;
    let Some(token) = request
        .header(HEADER)
        .or_else(|| request.cookie(COOKIE))
        .filter(|token| !token.trim().is_empty())
    else {
        return Ok(AuthenticateAnswer::new(Verdict::Unauthenticated {
            reason: "The request didn't come through Cloudflare Access: it has no Access token"
                .into(),
        }));
    };
    let kept: Option<Keys> = serde_json::from_value(request.kept.clone())
        .ok()
        .filter(|keys: &Keys| keys.issuer == issuer);
    let (mut keys, mut fetched) = match kept {
        Some(keys) if now - keys.fetched < KEYS_LAST => (keys, false),
        _ => (fetch_keys(host, &issuer, now)?, true),
    };
    let mut checked = verify(token, config, &keys, now);
    if let Err(Refusal::UnknownKey(kid)) = &checked
        && !fetched
        && now - keys.fetched >= REFETCH_AFTER
    {
        host.log(
            Level::Info,
            &format!("fetching the keys again: a token was signed with {kid}"),
        );
        keys = fetch_keys(host, &issuer, now)?;
        fetched = true;
        checked = verify(token, config, &keys, now);
    }
    let verdict = match checked {
        Ok(claims) if config.lets_in(&claims.user, &claims.groups) => Verdict::SignedIn {
            user: claims.user,
            groups: claims.groups,
            expires: Some(claims.expires),
        },
        Ok(claims) => Verdict::Forbidden {
            reason: format!(
                "{} is signed in to Cloudflare Access, but isn't one of the people allowed to use kubeslop here",
                claims.user
            ),
        },
        Err(Refusal::Untrusted(reason)) => Verdict::Unauthenticated { reason },
        Err(Refusal::UnknownKey(kid)) => Verdict::Unauthenticated {
            reason: format!(
                "The Cloudflare Access token was signed with a key ({kid}) your team doesn't publish"
            ),
        },
    };
    let answer = AuthenticateAnswer::new(verdict);
    Ok(match fetched {
        true => answer.keeping(json!(keys)),
        false => answer,
    })
}

/// Seconds since 1970, by the host's clock.
fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::sync::{Mutex, OnceLock};

    use kubeslop_extension::{ClusterInfo, HttpResponse, KubeRequest};
    use rsa::{
        RsaPrivateKey,
        pkcs1v15::SigningKey,
        signature::{SignatureEncoding as _, Signer as _},
        traits::PublicKeyParts as _,
    };

    use super::*;

    const TEAM: &str = "https://your-team.cloudflareaccess.com";
    const AUD: &str = "9674fff3ab648e9989860326ebdbf2ba28c9010bd472bc83bcae8dbf0b7ff94d";
    const NOW: i64 = 1_767_000_000;

    /// Made once: making RSA keys is slow.
    fn private(which: usize) -> &'static RsaPrivateKey {
        static KEYS: OnceLock<Vec<RsaPrivateKey>> = OnceLock::new();
        &KEYS.get_or_init(|| {
            let mut rng = rand::thread_rng();
            (0..2)
                .map(|_| RsaPrivateKey::new(&mut rng, 2048).unwrap())
                .collect()
        })[which]
    }

    fn published(which: usize, kid: &str) -> Key {
        let public = private(which).to_public_key();
        Key {
            kid: kid.into(),
            n: BASE64.encode(public.n().to_bytes_be()),
            e: BASE64.encode(public.e().to_bytes_be()),
        }
    }

    fn keys() -> Keys {
        Keys {
            issuer: TEAM.into(),
            fetched: NOW,
            keys: vec![published(0, "one")],
        }
    }

    fn config() -> Config {
        Config {
            team_domain: "your-team.cloudflareaccess.com".into(),
            audience: OneOrMore::One(AUD.into()),
            ..Config::default()
        }
    }

    fn claims() -> Value {
        json!({
            "aud": [AUD],
            "email": "you@example.com",
            "exp": NOW + 3600,
            "iat": NOW - 10,
            "nbf": NOW - 10,
            "iss": TEAM,
            "type": "app",
            "identity_nonce": "abc",
            "sub": "0d3b8c1e",
            "country": "NZ",
            "custom": { "groups": ["admin", "cf-access"] }
        })
    }

    /// A token signed by key `which`, named `kid`.
    fn token(which: usize, kid: &str, claims: &Value) -> String {
        let header = BASE64.encode(json!({ "alg": "RS256", "kid": kid, "typ": "JWT" }).to_string());
        let payload = BASE64.encode(claims.to_string());
        let signed = format!("{header}.{payload}");
        let signature = SigningKey::<Sha256>::new(private(which).clone()).sign(signed.as_bytes());
        format!("{signed}.{}", BASE64.encode(signature.to_bytes()))
    }

    #[test]
    fn a_good_token_names_who_it_is_for() {
        let claims = verify(&token(0, "one", &claims()), &config(), &keys(), NOW).unwrap();
        assert_eq!(
            claims,
            Claims {
                user: "you@example.com".into(),
                groups: vec!["admin".into(), "cf-access".into()],
                expires: NOW + 3600,
            }
        );
    }

    #[test]
    fn tokens_that_dont_check_out_are_refused() {
        let untrusted = |token: &str, config: &Config| {
            matches!(
                verify(token, config, &keys(), NOW),
                Err(Refusal::Untrusted(_))
            )
        };
        // Signed by a key that isn't the one it names.
        assert!(untrusted(&token(1, "one", &claims()), &config()));
        // Changed after it was signed.
        let good = token(0, "one", &claims());
        let mut parts: Vec<&str> = good.split('.').collect();
        let mut forged = claims();
        forged["email"] = json!("boss@example.com");
        let forged_payload = BASE64.encode(forged.to_string());
        parts[1] = &forged_payload;
        assert!(untrusted(&parts.join("."), &config()));
        // For another application, or from another team.
        let mut other = claims();
        other["aud"] = json!(["another"]);
        assert!(untrusted(&token(0, "one", &other), &config()));
        let mut other = claims();
        other["iss"] = json!("https://evil.cloudflareaccess.com");
        assert!(untrusted(&token(0, "one", &other), &config()));
        // Run out, or not yet valid, beyond the leeway.
        let mut other = claims();
        other["exp"] = json!(NOW - LEEWAY - 1);
        assert!(untrusted(&token(0, "one", &other), &config()));
        let mut other = claims();
        other["exp"] = json!(NOW - LEEWAY + 1);
        assert!(!untrusted(&token(0, "one", &other), &config()));
        let mut other = claims();
        other["nbf"] = json!(NOW + LEEWAY + 1);
        assert!(untrusted(&token(0, "one", &other), &config()));
        // Unsigned.
        let header = BASE64.encode(json!({ "alg": "none", "kid": "one" }).to_string());
        let payload = BASE64.encode(claims().to_string());
        assert!(untrusted(&format!("{header}.{payload}."), &config()));
        assert!(untrusted("not a token", &config()));
        // Nobody named.
        let mut other = claims();
        other.as_object_mut().unwrap().remove("email");
        assert!(untrusted(&token(0, "one", &other), &config()));
    }

    #[test]
    fn a_token_from_an_unknown_key_says_so() {
        assert_eq!(
            verify(&token(1, "two", &claims()), &config(), &keys(), NOW),
            Err(Refusal::UnknownKey("two".into()))
        );
    }

    #[test]
    fn service_tokens_and_other_claims_are_read() {
        let mut service = claims();
        service.as_object_mut().unwrap().remove("email");
        service["common_name"] = json!("abc.access");
        service["groups"] = json!(["robots"]);
        service.as_object_mut().unwrap().remove("custom");
        let claims = verify(&token(0, "one", &service), &config(), &keys(), NOW).unwrap();
        assert_eq!(claims.user, "abc.access");
        assert_eq!(claims.groups, vec!["robots".to_string()]);
        let config = Config {
            groups_claim: Some("custom.teams".into()),
            audience: OneOrMore::More(vec!["other".into(), AUD.into()]),
            team_domain: "https://Your-Team.cloudflareaccess.com/".into(),
            ..config()
        };
        let mut teams = super::tests::claims();
        teams["custom"]["teams"] = json!(["ops"]);
        let claims = verify(&token(0, "one", &teams), &config, &keys(), NOW).unwrap();
        assert_eq!(claims.groups, vec!["ops".to_string()]);
    }

    /// Answers for the team's keys with those it is given, counting how often it is asked.
    struct FakeHost {
        config: Value,
        published: Mutex<Vec<Key>>,
        fetched: Mutex<Vec<String>>,
    }

    impl FakeHost {
        fn new(published: Vec<Key>) -> Self {
            Self {
                config: json!({ "teamDomain": "your-team.cloudflareaccess.com", "audience": AUD }),
                published: Mutex::new(published),
                fetched: Mutex::default(),
            }
        }

        fn times_fetched(&self) -> usize {
            self.fetched.lock().unwrap().len()
        }
    }

    impl Host for FakeHost {
        fn kubernetes(&self, _: KubeRequest) -> Result<Value, Error> {
            panic!("signing in never reaches the cluster")
        }

        fn config(&self) -> Value {
            self.config.clone()
        }

        fn log(&self, _: Level, _: &str) {}

        fn cluster(&self) -> ClusterInfo {
            ClusterInfo {
                context: "".into(),
                kubeconfig_names: Vec::new(),
                in_cluster: true,
            }
        }

        fn fetch(&self, request: HttpRequest) -> Result<kubeslop_extension::HttpResponse, Error> {
            self.fetched.lock().unwrap().push(request.url.clone());
            assert_eq!(request.url, format!("{TEAM}/cdn-cgi/access/certs"));
            assert!(request.credentials.is_none());
            let keys: Vec<Value> = self
                .published
                .lock()
                .unwrap()
                .iter()
                .map(|key| json!({ "kid": key.kid, "kty": "RSA", "alg": "RS256", "use": "sig", "e": key.e, "n": key.n }))
                .collect();
            Ok(HttpResponse {
                status: 200,
                headers: Vec::new(),
                body: json!({ "keys": keys, "public_cert": {}, "public_certs": [] }).to_string(),
            })
        }
    }

    fn request(token: &str, kept: Value) -> AuthenticateRequest {
        AuthenticateRequest {
            headers: vec![(HEADER.into(), token.into())],
            kept,
        }
    }

    #[test]
    fn keys_are_fetched_once_and_kept() {
        let host = FakeHost::new(vec![published(0, "one")]);
        let good = token(0, "one", &claims());
        let answer = authenticate(&host, &config(), &request(&good, Value::Null), NOW).unwrap();
        assert!(
            matches!(answer.verdict, Verdict::SignedIn { ref user, expires: Some(_), .. } if user == "you@example.com")
        );
        let kept = answer.keep.unwrap();
        assert_eq!(host.times_fetched(), 1);
        // Handed back, they are used as they are.
        let answer =
            authenticate(&host, &config(), &request(&good, kept.clone()), NOW + 5).unwrap();
        assert!(matches!(answer.verdict, Verdict::SignedIn { .. }));
        assert_eq!(answer.keep, None);
        assert_eq!(host.times_fetched(), 1);
        // Until they are old.
        authenticate(&host, &config(), &request(&good, kept), NOW + KEYS_LAST).unwrap();
        assert_eq!(host.times_fetched(), 2);
    }

    #[test]
    fn an_unknown_key_fetches_the_keys_again() {
        let host = FakeHost::new(vec![published(0, "one")]);
        let first = authenticate(
            &host,
            &config(),
            &request(&token(0, "one", &claims()), Value::Null),
            NOW,
        )
        .unwrap();
        let kept = first.keep.unwrap();
        // Access starts signing with a new key.
        host.published.lock().unwrap().push(published(1, "two"));
        let rotated = token(1, "two", &claims());
        let later = NOW + REFETCH_AFTER;
        let answer =
            authenticate(&host, &config(), &request(&rotated, kept.clone()), later).unwrap();
        assert!(matches!(answer.verdict, Verdict::SignedIn { .. }));
        assert_eq!(host.times_fetched(), 2);
        let kept_now: Keys = serde_json::from_value(answer.keep.unwrap()).unwrap();
        assert_eq!(kept_now.keys.len(), 2);

        // A made-up key doesn't keep it fetching.
        let made_up = token(1, "three", &claims());
        let answer = authenticate(&host, &config(), &request(&made_up, kept), NOW + 1).unwrap();
        assert!(matches!(answer.verdict, Verdict::Unauthenticated { .. }));
        assert_eq!(host.times_fetched(), 2);
    }

    #[test]
    fn requests_without_a_good_token_are_refused() {
        let host = FakeHost::new(vec![published(0, "one")]);
        let nothing = AuthenticateRequest::default();
        let answer = authenticate(&host, &config(), &nothing, NOW).unwrap();
        assert!(matches!(answer.verdict, Verdict::Unauthenticated { .. }));
        assert_eq!(host.times_fetched(), 0, "nothing to check, nothing fetched");
        let forged = token(1, "one", &claims());
        let answer = authenticate(&host, &config(), &request(&forged, Value::Null), NOW).unwrap();
        assert!(matches!(answer.verdict, Verdict::Unauthenticated { .. }));
        // The browser's cookie does as well as the header.
        let cookie = AuthenticateRequest {
            headers: vec![(
                "cookie".into(),
                format!("a=b; {COOKIE}={}", token(0, "one", &claims())),
            )],
            kept: Value::Null,
        };
        let answer = authenticate(&host, &config(), &cookie, NOW).unwrap();
        assert!(matches!(answer.verdict, Verdict::SignedIn { .. }));
    }

    #[test]
    fn the_settings_can_let_in_only_some() {
        let host = FakeHost::new(vec![published(0, "one")]);
        let good = request(&token(0, "one", &claims()), Value::Null);
        let only = |emails: &[&str], groups: &[&str]| {
            let config = Config {
                allowed_emails: emails.iter().map(|email| email.to_string()).collect(),
                allowed_groups: groups.iter().map(|group| group.to_string()).collect(),
                ..config()
            };
            authenticate(&host, &config, &good, NOW).unwrap().verdict
        };
        assert!(matches!(only(&[], &["admin"]), Verdict::SignedIn { .. }));
        assert!(matches!(
            only(&["You@Example.com"], &[]),
            Verdict::SignedIn { .. }
        ));
        assert!(matches!(
            only(&["@example.com"], &[]),
            Verdict::SignedIn { .. }
        ));
        assert!(matches!(
            only(&["boss@example.com"], &["ops"]),
            Verdict::Forbidden { .. }
        ));
        assert!(matches!(
            only(&["@example.org"], &[]),
            Verdict::Forbidden { .. }
        ));
    }

    #[test]
    fn settings_that_say_nothing_are_an_error() {
        let host = FakeHost::new(Vec::new());
        let good = request("x", Value::Null);
        let missing_audience = Config {
            audience: OneOrMore::More(Vec::new()),
            ..config()
        };
        assert!(authenticate(&host, &missing_audience, &good, NOW).is_err());
        let missing_team = Config {
            team_domain: "".into(),
            ..config()
        };
        assert!(authenticate(&host, &missing_team, &good, NOW).is_err());
        let not_a_domain = Config {
            team_domain: "evil.example/path?".into(),
            ..config()
        };
        assert!(authenticate(&host, &not_a_domain, &good, NOW).is_err());
    }
}
