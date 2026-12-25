//! Single sign-on through OpenID Connect (authorization code + PKCE), design #908.
//!
//! SSO is another way to mint the same [`Session`]: after a verified login the callback hands the
//! browser an ordinary `wayhouse_ui_session` cookie, so [`crate::auth::check_role`] and `X-Actor`
//! stay as they are. Nothing about the login is stored on the server: `state`, `nonce`, the PKCE
//! verifier and the page to return to travel in one sealed cookie (AES-256-GCM, single use), so
//! the callback works on whichever UI instance receives it.
//!
//! Every request to the identity provider goes through [`Oidc::http`], a client that refuses
//! non-public destinations and never follows a redirect. The ID token is checked by the
//! `openidconnect` crate (signature, `iss`, `aud`, `exp`, `nonce`) with the algorithms narrowed
//! to RS256, ES256 and EdDSA and no shared-secret verification, so HS256 with the client secret
//! (algorithm confusion) is rejected. Roles come from a group claim; no mapped group, no login.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use aws_lc_rs::aead::{Aad, LessSafeKey, Nonce as AeadNonce, UnboundKey, AES_256_GCM};
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::get;
use axum::{Json, Router};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use openidconnect::core::{
    CoreAuthenticationFlow, CoreClient, CoreIdToken, CoreIdTokenVerifier, CoreJwsSigningAlgorithm,
};
use openidconnect::{
    AuthorizationCode, ClientId, ClientSecret, CsrfToken, HttpRequest, HttpResponse, IssuerUrl,
    LogoutRequest, Nonce, PkceCodeChallenge, PkceCodeVerifier, PostLogoutRedirectUrl,
    ProviderMetadataWithLogout as CoreProviderMetadata, RedirectUrl, Scope,
};
use rand::RngCore;
use serde::{Deserialize, Serialize};

use crate::api::AppState;
use crate::registry_client::{url_refusal, PublicOnlyResolver};

/// Why a URL may not be fetched, or `None`. Normally https and a public address (names are
/// judged by the resolver). With the development flag, only a loopback host is allowed, over
/// http or https, and nothing else: the flag never opens private networks.
fn endpoint_refusal(url: &openidconnect::url::Url, dev_loopback: bool) -> Option<String> {
    if dev_loopback {
        return (!is_loopback(url)).then(|| {
            "only a loopback address is allowed with --oidc-allow-insecure-loopback".to_string()
        });
    }
    url_refusal(url, false, false).map(|e| e.to_string())
}
use crate::role::Role;
use crate::session::Session;

/// The login attempt lives this long between the redirect out and the callback.
const LOGIN_TTL: Duration = Duration::from_secs(600);
/// Largest answer read from the identity provider (discovery, key set, token).
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
/// The discovery document and key set are fetched again after this long.
const REFRESH_AFTER: Duration = Duration::from_secs(3600);
/// A failed or forced refresh is not repeated sooner than this (an unknown `kid` flood must not
/// make us hammer the provider).
const REFRESH_MIN_GAP: Duration = Duration::from_secs(300);
/// The first discovery is retried no sooner than this, so the login page cannot hammer it either.
const RETRY_GAP: Duration = Duration::from_secs(10);
/// The last good key set is served for at most this long while the provider is down.
const STALE_LIMIT: Duration = Duration::from_secs(24 * 3600);
/// Code exchanges per minute, all clients together.
const EXCHANGES_PER_MINUTE: u32 = 60;
/// Longest `return_to` kept.
const MAX_RETURN_TO: usize = 512;
/// Largest ID token kept for sign-out at the provider. It travels in the end-session URL
/// (`id_token_hint`), so a bigger one is left out and only `client_id` is sent.
const MAX_SEALED_ID_TOKEN: usize = 4 * 1024;
/// What the sealed ID token is bound to, so it never opens as a login cookie or the reverse.
const ID_TOKEN_AAD: &[u8] = b"wayhouse-oidc-id-token";
/// Longest display name put into the session (it travels as `X-Actor`).
const MAX_DISPLAY: usize = 64;

/// Everything the login needs from the command line. No `Debug`: it holds the client secret.
pub struct OidcConfig {
    /// `None` for the single provider set with the `--oidc-*` flags (login at `/ui/oidc/login`).
    /// A name puts the provider at `/ui/oidc/<name>/login`, prefixes its users `sso:<name>:` and
    /// keeps its login cookie from being used at another provider.
    pub name: Option<String>,
    pub issuer: String,
    pub client_id: String,
    pub client_secret: Option<String>,
    /// Scopes beyond `openid`.
    pub scopes: Vec<String>,
    /// How browsers reach this UI, e.g. `https://ui.example.com` (no path).
    pub public_url: String,
    pub groups_claim: String,
    /// `(role, group)`; several groups may map to one role.
    pub role_map: Vec<(Role, String)>,
    pub display_claim: String,
    pub session_max_age: Duration,
    pub clock_skew: Duration,
    /// Allow an `http://` issuer on a loopback address (development and tests only).
    pub allow_insecure_loopback: bool,
    /// Sealing keys for the login cookie: the first seals, all open (rotation). Empty means a
    /// random key for this process (right for one replica).
    pub state_keys: Vec<[u8; 32]>,
    /// `--oidc-allow-file`: when set, a user must be listed there as well (see `oidc_allow`).
    pub allow_file: Option<std::path::PathBuf>,
}

/// A provider name is a URL path segment and part of the audit name: short and plain.
pub fn valid_provider_name(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !name.starts_with('-')
}

impl OidcConfig {
    /// The startup rules: https everywhere except loopback development, at least one role
    /// mapping (an empty map would deny everyone), and no accidental one-way door (D8A).
    pub fn validate(&self, local_login: bool, oidc_only: bool) -> Result<(), String> {
        let public = openidconnect::url::Url::parse(&self.public_url)
            .map_err(|e| format!("--oidc-public-url is not a URL: {e}"))?;
        if public.scheme() != "https" && !(public.scheme() == "http" && is_loopback(&public)) {
            return Err("--oidc-public-url must be https (http only for localhost): the login cookie needs it".into());
        }
        let issuer = openidconnect::url::Url::parse(&self.issuer)
            .map_err(|e| format!("--oidc-issuer is not a URL: {e}"))?;
        let issuer_ok = issuer.scheme() == "https"
            || (issuer.scheme() == "http" && self.allow_insecure_loopback && is_loopback(&issuer));
        if !issuer_ok {
            return Err("--oidc-issuer must be an https URL".into());
        }
        if self.role_map.is_empty() {
            return Err(
                "--oidc-role-map needs at least one role=group entry, or nobody could sign in"
                    .into(),
            );
        }
        if self.client_id.is_empty() {
            return Err("--oidc-client-id is empty".into());
        }
        if !local_login && !oidc_only {
            return Err("SSO is configured but no local login is: add --users-file or --ui-password-file as the break-glass login, or pass --oidc-only to run without one".into());
        }
        Ok(())
    }
}

/// `admin=group,viewer=group2` entries from `--oidc-role-map`.
pub fn parse_role_map(entries: &[String]) -> anyhow::Result<Vec<(Role, String)>> {
    entries
        .iter()
        .map(|e| {
            let (role, group) = e
                .split_once('=')
                .ok_or_else(|| anyhow::anyhow!("--oidc-role-map entry {e:?} is not role=group"))?;
            let role = match role.trim() {
                "admin" => Role::Admin,
                "operator" => Role::Operator,
                "viewer" => Role::Viewer,
                other => anyhow::bail!(
                    "--oidc-role-map: unknown role {other:?} (admin, operator, viewer)"
                ),
            };
            let group = group.trim();
            anyhow::ensure!(
                !group.is_empty(),
                "--oidc-role-map entry {e:?} has no group"
            );
            Ok((role, group.to_string()))
        })
        .collect()
}

/// Reads the sealing keys: each file needs 32 or more bytes, hashed down to the AES-256 key.
pub fn load_state_keys(paths: &[std::path::PathBuf]) -> anyhow::Result<Vec<[u8; 32]>> {
    use sha2::{Digest, Sha256};
    paths
        .iter()
        .map(|p| {
            let bytes = std::fs::read(p)
                .map_err(|e| anyhow::anyhow!("--oidc-state-key-file {}: {e}", p.display()))?;
            anyhow::ensure!(
                bytes.len() >= 32,
                "--oidc-state-key-file {} holds {} bytes, need at least 32 random ones",
                p.display(),
                bytes.len()
            );
            Ok(Sha256::digest(&bytes).into())
        })
        .collect()
}

fn is_loopback(url: &openidconnect::url::Url) -> bool {
    match url.host() {
        Some(openidconnect::url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(openidconnect::url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(openidconnect::url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// What the login cookie seals.
#[derive(Serialize, Deserialize)]
struct Pending {
    state: String,
    nonce: String,
    verifier: String,
    return_to: String,
    /// The provider the login started at (empty for the unnamed one). The callback at another
    /// provider refuses it, so a code or cookie from one provider is never redeemed at another.
    #[serde(default)]
    provider: String,
    /// Unix seconds.
    exp: u64,
}

struct Loaded {
    meta: Option<std::sync::Arc<CoreProviderMetadata>>,
    loaded_at: Option<Instant>,
    last_attempt: Option<Instant>,
}

pub struct Oidc {
    cfg: OidcConfig,
    keys: Vec<LessSafeKey>,
    http: reqwest::Client,
    cookie_name: &'static str,
    secure: bool,
    loaded: tokio::sync::Mutex<Loaded>,
    allow: std::sync::RwLock<Option<crate::oidc_allow::AllowList>>,
    refresh_gap: Duration,
    exchanges: Mutex<(Instant, u32)>,
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct Fetch(String);

/// One request to the identity provider: https and public addresses only (the resolver judges
/// names), no redirects, at most [`MAX_RESPONSE_BYTES`] back.
async fn fetch(
    http: reqwest::Client,
    allow_loopback: bool,
    req: HttpRequest,
) -> Result<HttpResponse, Fetch> {
    let (parts, body) = req.into_parts();
    let url = reqwest::Url::parse(&parts.uri.to_string()).map_err(|e| Fetch(e.to_string()))?;
    if let Some(why) = endpoint_refusal(&url, allow_loopback) {
        return Err(Fetch(why));
    }
    let mut resp = http
        .request(parts.method, url)
        .headers(parts.headers)
        .body(body)
        .send()
        .await
        .map_err(|e| Fetch(wayhouse_http::error_chain(&e)))?;
    let mut out = openidconnect::http::Response::builder().status(resp.status());
    for (k, v) in resp.headers() {
        out = out.header(k, v);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| Fetch(e.to_string()))? {
        if bytes.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err(Fetch("response too large".into()));
        }
        bytes.extend_from_slice(&chunk);
    }
    out.body(bytes).map_err(|e| Fetch(e.to_string()))
}

impl Oidc {
    pub fn new(mut cfg: OidcConfig) -> Self {
        cfg.public_url = cfg.public_url.trim_end_matches('/').to_string();
        cfg.clock_skew = cfg.clock_skew.min(Duration::from_secs(300));
        if cfg.state_keys.is_empty() {
            tracing::warn!(
                "no --oidc-state-key-file: a random key for this process seals the login cookie; several UI instances need one shared key"
            );
            let mut k = [0u8; 32];
            rand::thread_rng().fill_bytes(&mut k);
            cfg.state_keys.push(k);
        }
        let keys = cfg
            .state_keys
            .iter()
            .map(|k| {
                LessSafeKey::new(UnboundKey::new(&AES_256_GCM, k).expect("a 32-byte AES-256 key"))
            })
            .collect();
        let mut builder = wayhouse_http::external_builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(10));
        if !cfg.allow_insecure_loopback {
            builder = builder.dns_resolver(std::sync::Arc::new(PublicOnlyResolver));
        }
        let secure = cfg.public_url.starts_with("https://");
        Oidc {
            http: builder.build().expect("static client configuration"),
            // `__Host-` needs `Secure`, which a plain-http loopback development UI cannot set.
            cookie_name: if secure {
                "__Host-wayhouse_oidc"
            } else {
                "wayhouse_oidc"
            },
            secure,
            keys,
            cfg,
            loaded: tokio::sync::Mutex::new(Loaded {
                meta: None,
                loaded_at: None,
                last_attempt: None,
            }),
            allow: std::sync::RwLock::new(None),
            refresh_gap: REFRESH_MIN_GAP,
            exchanges: Mutex::new((Instant::now(), 0)),
        }
    }

    /// Tests only: a shorter pause between key-set refreshes.
    #[doc(hidden)]
    pub fn with_refresh_gap(mut self, gap: Duration) -> Self {
        self.refresh_gap = gap;
        self
    }

    /// Reads `--oidc-allow-file` (startup and `SIGHUP`). A file that does not parse leaves the list
    /// in force as it was and says why; at startup the caller turns that into a refusal to start.
    pub fn reload_allow(&self) -> anyhow::Result<()> {
        let Some(path) = &self.cfg.allow_file else {
            return Ok(());
        };
        let list = crate::oidc_allow::AllowList::load(path)?;
        tracing::info!(entries = list.len(), "loaded the SSO allow-file");
        *self
            .allow
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(list);
        Ok(())
    }

    /// Applies the allow-file to a user the group map already admitted. With the file set but
    /// never loaded (cannot happen after startup) nobody is admitted.
    fn allow(&self, claims: &serde_json::Value, subject: &str, mapped: Role) -> Option<Role> {
        if self.cfg.allow_file.is_none() {
            return Some(mapped);
        }
        let guard = self
            .allow
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let list = guard.as_ref()?;
        let email = claims.get("email").and_then(|v| v.as_str());
        let verified = claims.get("email_verified") == Some(&serde_json::Value::Bool(true));
        list.admit(&self.cfg.issuer, subject, email, verified, mapped)
    }

    pub fn session_max_age(&self) -> Duration {
        self.cfg.session_max_age
    }

    /// Whether an allow-file is configured (so a `SIGHUP` has something to reload).
    pub fn has_allow_file(&self) -> bool {
        self.cfg.allow_file.is_some()
    }

    /// The provider's name; `None` for the one set with the plain flags.
    pub fn name(&self) -> Option<&str> {
        self.cfg.name.as_deref()
    }

    fn redirect_uri(&self) -> String {
        match &self.cfg.name {
            Some(n) => format!("{}/ui/oidc/{n}/callback", self.cfg.public_url),
            None => format!("{}/ui/oidc/callback", self.cfg.public_url),
        }
    }

    // ---- the identity provider's metadata -------------------------------------------------

    /// The provider's metadata and key set. `force` asks for a fresh copy (an unknown signing
    /// key), at most once per [`REFRESH_MIN_GAP`]. The last good copy is served while the
    /// provider is down, for up to [`STALE_LIMIT`].
    async fn metadata(&self, force: bool) -> Result<std::sync::Arc<CoreProviderMetadata>, ()> {
        let mut g = self.loaded.lock().await;
        let now = Instant::now();
        let age = g.loaded_at.map(|t| now.duration_since(t));
        let since_attempt = g.last_attempt.map(|t| now.duration_since(t));
        if let (Some(meta), Some(age)) = (&g.meta, age) {
            let fresh = age < REFRESH_AFTER && !force;
            // Once the copy is too old to serve, the provider is retried as often as for a first
            // load, so a long outage ends soon after the provider is back.
            let gap = if age < STALE_LIMIT {
                self.refresh_gap
            } else {
                RETRY_GAP
            };
            let too_soon = since_attempt.is_some_and(|s| s < gap);
            // The last good copy is never served past STALE_LIMIT, not even between attempts.
            if fresh || (too_soon && age < STALE_LIMIT) {
                return Ok(meta.clone());
            }
            if too_soon {
                return Err(());
            }
        } else if since_attempt.is_some_and(|s| s < RETRY_GAP) {
            return Err(());
        }
        g.last_attempt = Some(now);
        let found = self.discover().await;
        // Counted from the end: a try that timed out must not have used up its own pause, or
        // every waiting sign-in tries again. (Also set above, for a caller that hangs up.)
        g.last_attempt = Some(Instant::now());
        match found {
            Ok(meta) => {
                let meta = std::sync::Arc::new(meta);
                g.meta = Some(meta.clone());
                g.loaded_at = Some(now);
                Ok(meta)
            }
            Err(e) => {
                tracing::warn!(provider = self.cfg.name.as_deref().unwrap_or(""), error = %e, "OIDC discovery failed");
                match (&g.meta, age) {
                    (Some(meta), Some(age)) if age < STALE_LIMIT => Ok(meta.clone()),
                    _ => Err(()),
                }
            }
        }
    }

    async fn discover(&self) -> Result<CoreProviderMetadata, String> {
        let allow = self.cfg.allow_insecure_loopback;
        let call = |req: HttpRequest| fetch(self.http.clone(), allow, req);
        let issuer = IssuerUrl::new(self.cfg.issuer.clone()).map_err(|e| e.to_string())?;
        let meta = CoreProviderMetadata::discover_async(issuer, &call)
            .await
            .map_err(|e| e.to_string())?;
        // Every endpoint the document names is fetched later, so each gets the same URL checks.
        let endpoints = [
            Some(meta.authorization_endpoint().url()),
            meta.token_endpoint().map(openidconnect::TokenUrl::url),
            Some(meta.jwks_uri().url()),
            meta.userinfo_endpoint()
                .map(openidconnect::UserInfoUrl::url),
        ];
        for url in endpoints.into_iter().flatten() {
            if let Some(why) = endpoint_refusal(url, allow) {
                return Err(format!("the provider names an unusable endpoint: {why}"));
            }
        }
        Ok(meta)
    }

    // ---- the sealed login cookie ------------------------------------------------------------

    /// AES-256-GCM under the first key, a random nonce in front, `aad` bound in so a value sealed
    /// for one purpose never opens for another.
    fn seal_bytes(&self, aad: &[u8], plain: &[u8]) -> String {
        let mut buf = plain.to_vec();
        let mut nonce = [0u8; 12];
        rand::thread_rng().fill_bytes(&mut nonce);
        self.keys[0]
            .seal_in_place_append_tag(
                AeadNonce::assume_unique_for_key(nonce),
                Aad::from(aad),
                &mut buf,
            )
            .expect("sealing in memory cannot fail");
        let mut out = nonce.to_vec();
        out.extend_from_slice(&buf);
        URL_SAFE_NO_PAD.encode(out)
    }

    /// The reverse of [`seal_bytes`](Self::seal_bytes), trying every key (rotation).
    fn open_bytes(&self, aad: &[u8], value: &str) -> Option<Vec<u8>> {
        let raw = URL_SAFE_NO_PAD.decode(value).ok()?;
        if raw.len() < 12 + 16 {
            return None;
        }
        let (nonce, sealed) = raw.split_at(12);
        for key in &self.keys {
            let mut buf = sealed.to_vec();
            let nonce = AeadNonce::try_assume_unique_for_key(nonce).ok()?;
            if let Ok(plain) = key.open_in_place(nonce, Aad::from(aad), &mut buf) {
                return Some(plain.to_vec());
            }
        }
        None
    }

    fn seal(&self, p: &Pending) -> String {
        let buf = serde_json::to_vec(p).expect("plain struct");
        self.seal_bytes(self.cookie_name.as_bytes(), &buf)
    }

    fn open(&self, value: &str) -> Option<Pending> {
        let plain = self.open_bytes(self.cookie_name.as_bytes(), value)?;
        let p: Pending = serde_json::from_slice(&plain).ok()?;
        (p.exp > unix_now()).then_some(p)
    }

    // ---- sign-out at the provider (RP-initiated logout, D2B) ---------------------------------

    /// The ID token sealed for the session record, or `None` when it is too large to keep (the
    /// sign-out then ends the console session only). A different AAD than the login cookie's, so
    /// one can never be passed off as the other.
    pub fn seal_id_token(&self, jwt: &str) -> Option<String> {
        if jwt.len() > MAX_SEALED_ID_TOKEN {
            tracing::warn!("the ID token is too large to keep for sign-out at the provider");
            return None;
        }
        Some(self.seal_bytes(ID_TOKEN_AAD, jwt.as_bytes()))
    }

    /// Where the browser goes to end the provider's own session, or `None` when the provider has
    /// no usable `end_session_endpoint` (none, unreachable, or not https/public: then only the
    /// console session ends). The ID token is the hint when it was kept and still opens, else
    /// only `client_id` identifies the client. Nothing in it comes from the request: the endpoint
    /// is the provider's own, the return address is this console's front page (T22).
    pub async fn logout_url(&self, sealed_id_token: Option<&str>) -> Option<String> {
        let id_token: Option<CoreIdToken> = sealed_id_token
            .and_then(|s| self.open_bytes(ID_TOKEN_AAD, s))
            .and_then(|b| String::from_utf8(b).ok())
            .and_then(|jwt| serde_json::from_value(serde_json::Value::String(jwt)).ok());
        let meta = self.metadata(false).await.ok()?;
        let endpoint = meta.additional_metadata().end_session_endpoint.clone()?;
        if let Some(why) = endpoint_refusal(endpoint.url(), self.cfg.allow_insecure_loopback) {
            tracing::warn!(
                provider = self.cfg.name.as_deref().unwrap_or(""),
                why,
                "ignoring the provider's end_session_endpoint; signing out of the console only"
            );
            return None;
        }
        let back = PostLogoutRedirectUrl::new(format!("{}/", self.cfg.public_url)).ok()?;
        let mut req = LogoutRequest::from(endpoint);
        if let Some(t) = &id_token {
            req = req.set_id_token_hint(t);
        }
        let url = req
            .set_client_id(ClientId::new(self.cfg.client_id.clone()))
            .set_post_logout_redirect_uri(back)
            .set_state(CsrfToken::new_random())
            .http_get_url();
        Some(url.to_string())
    }

    fn cookie(&self, value: &str, max_age: u64) -> String {
        format!(
            "{}={value}; HttpOnly; Path=/; SameSite=Lax; Max-Age={max_age}{}",
            self.cookie_name,
            if self.secure { "; Secure" } else { "" }
        )
    }

    // ---- token checks and role mapping --------------------------------------------------------

    fn verifier(&self, meta: &CoreProviderMetadata) -> CoreIdTokenVerifier<'static> {
        let skew = chrono::Duration::from_std(self.cfg.clock_skew).unwrap_or_default();
        // No client secret on the verifier: a token signed with HS256 (keyed by the secret) can
        // never verify.
        CoreIdTokenVerifier::new_public_client(
            ClientId::new(self.cfg.client_id.clone()),
            meta.issuer().clone(),
            meta.jwks().clone(),
        )
        .set_allowed_algs([
            CoreJwsSigningAlgorithm::RsaSsaPkcs1V15Sha256,
            CoreJwsSigningAlgorithm::EcdsaP256Sha256,
            CoreJwsSigningAlgorithm::EdDsa,
        ])
        .set_time_fn(move || chrono::Utc::now() - skew)
        .set_issue_time_verifier_fn(move |iat| {
            if iat > chrono::Utc::now() + skew {
                Err("issued in the future".to_string())
            } else {
                Ok(())
            }
        })
    }

    /// Maps the verified token's claims to a role and a display name, or says why not.
    fn map_claims(
        &self,
        claims: &serde_json::Value,
        subject: &str,
    ) -> Result<(Role, String), &'static str> {
        let mut groups: Vec<&str> = Vec::new();
        match claims.get(&self.cfg.groups_claim) {
            Some(serde_json::Value::Array(a)) => groups.extend(a.iter().filter_map(|v| v.as_str())),
            Some(serde_json::Value::String(s)) => groups.extend(s.split(' ')),
            _ => {}
        }
        let role = self
            .cfg
            .role_map
            .iter()
            .filter(|(_, g)| groups.contains(&g.as_str()))
            .map(|(r, _)| *r)
            .max()
            .ok_or("role")?;
        let text = |k: &str| {
            claims
                .get(k)
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
        };
        let name = text(&self.cfg.display_claim)
            .or_else(|| {
                (claims.get("email_verified") == Some(&serde_json::Value::Bool(true)))
                    .then(|| text("email"))
                    .flatten()
            })
            .unwrap_or(subject);
        Ok((role, display_name(self.cfg.name.as_deref(), name)))
    }

    /// The UserInfo answer for `access_token` (D5B): the claims the ID token left out. The
    /// answer's `sub` must be the ID token's (OIDC Core section 5.3.2: otherwise it
    /// is another person's data). `Err(true)` is a hard refusal (a substituted subject);
    /// `Err(false)` means only that nothing usable came back.
    async fn userinfo(
        &self,
        meta: &CoreProviderMetadata,
        access_token: &str,
        subject: &str,
    ) -> Result<serde_json::Value, (bool, &'static str)> {
        let url = meta
            .userinfo_endpoint()
            .map(openidconnect::UserInfoUrl::url)
            .ok_or((false, "no userinfo endpoint"))?;
        let bearer = header::HeaderValue::from_str(&format!("Bearer {access_token}"))
            .map_err(|_| (false, "unusable access token"))?;
        let req = openidconnect::http::Request::builder()
            .method(openidconnect::http::Method::GET)
            .uri(url.as_str())
            .header(header::AUTHORIZATION, bearer)
            .header(header::ACCEPT, "application/json")
            .body(Vec::new())
            .map_err(|_| (false, "bad userinfo request"))?;
        let resp = fetch(self.http.clone(), self.cfg.allow_insecure_loopback, req)
            .await
            .map_err(|_| (false, "userinfo unreachable"))?;
        if resp.status() != StatusCode::OK {
            return Err((false, "userinfo refused"));
        }
        let is_json = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                v.trim()
                    .to_ascii_lowercase()
                    .starts_with("application/json")
            });
        if !is_json {
            // A signed (JWT) answer is not supported; it is not trusted unread either.
            return Err((false, "userinfo is not plain json"));
        }
        let info: serde_json::Value =
            serde_json::from_slice(resp.body()).map_err(|_| (false, "userinfo is not json"))?;
        if info.get("sub").and_then(|v| v.as_str()) != Some(subject) {
            return Err((true, "userinfo subject differs from the id token"));
        }
        Ok(info)
    }

    /// Fills the claims the ID token lacks from a UserInfo answer; the token's own claims always
    /// win. The email pair comes over only together, so a verified flag never lands on another
    /// address.
    fn merge_userinfo(&self, payload: &mut serde_json::Value, info: &serde_json::Value) {
        let (Some(target), Some(source)) = (payload.as_object_mut(), info.as_object()) else {
            return;
        };
        for k in [&self.cfg.groups_claim, &self.cfg.display_claim] {
            // The email pair is copied below, together or not at all: an address taken here (a
            // display claim of `email`) would arrive without its verified flag, or beside another's.
            if k == "email" || k == "email_verified" {
                continue;
            }
            if !target.contains_key(k.as_str()) {
                if let Some(v) = source.get(k.as_str()) {
                    target.insert(k.clone(), v.clone());
                }
            }
        }
        if !target.contains_key("email") && !target.contains_key("email_verified") {
            for k in ["email", "email_verified"] {
                if let Some(v) = source.get(k) {
                    target.insert(k.to_string(), v.clone());
                }
            }
        }
    }

    fn take_exchange(&self) -> bool {
        let mut g = self
            .exchanges
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if g.0.elapsed() >= Duration::from_secs(60) {
            *g = (Instant::now(), 0);
        }
        g.1 += 1;
        g.1 <= EXCHANGES_PER_MINUTE
    }
}

/// The audit name of an SSO user: `sso:` keeps it apart from a local user of the same name.
/// Printable ASCII only and short, since it goes out as the `X-Actor` header.
fn display_name(provider: Option<&str>, name: &str) -> String {
    let clean: String = name
        .chars()
        .take(MAX_DISPLAY)
        .map(|c| {
            if c.is_ascii_graphic() || c == ' ' {
                c
            } else {
                '?'
            }
        })
        .collect();
    match provider {
        Some(p) => format!("sso:{p}:{clean}"),
        None => format!("sso:{clean}"),
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// A same-origin path, or `/`. Never `//host`, `/\host`, a scheme, or a control character.
pub fn safe_return_to(raw: &str) -> String {
    let ok = raw.len() <= MAX_RETURN_TO
        && raw.starts_with('/')
        && !raw.starts_with("//")
        && !raw.contains('\\')
        && !raw.chars().any(char::is_control);
    if ok {
        raw.to_string()
    } else {
        "/".to_string()
    }
}

// ---- HTTP ------------------------------------------------------------------------------------

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/ui/oidc/status", get(status))
        .route("/ui/oidc/login", get(login_unnamed))
        .route("/ui/oidc/callback", get(callback_unnamed))
        .route("/ui/oidc/{name}/login", get(login_named))
        .route("/ui/oidc/{name}/callback", get(callback_named))
}

type Peer = Option<axum::Extension<axum::extract::ConnectInfo<wayhouse_http::tls::PeerAddr>>>;
type LoginParams = Result<Query<LoginQuery>, axum::extract::rejection::QueryRejection>;
type CallbackParams = Result<Query<CallbackQuery>, axum::extract::rejection::QueryRejection>;

async fn login_unnamed(
    State(state): State<AppState>,
    peer: Peer,
    headers: HeaderMap,
    q: LoginParams,
) -> Response {
    let oidc = state.oidc_named(None);
    login(state, oidc, peer, headers, q).await
}

async fn login_named(
    State(state): State<AppState>,
    axum::extract::Path(name): axum::extract::Path<String>,
    peer: Peer,
    headers: HeaderMap,
    q: LoginParams,
) -> Response {
    let oidc = state.oidc_named(Some(&name));
    login(state, oidc, peer, headers, q).await
}

async fn callback_unnamed(
    State(state): State<AppState>,
    peer: Peer,
    headers: HeaderMap,
    q: CallbackParams,
) -> Response {
    let oidc = state.oidc_named(None);
    callback(state, oidc, peer, headers, q).await
}

async fn callback_named(
    State(state): State<AppState>,
    axum::extract::Path(name): axum::extract::Path<String>,
    peer: Peer,
    headers: HeaderMap,
    q: CallbackParams,
) -> Response {
    let oidc = state.oidc_named(Some(&name));
    callback(state, oidc, peer, headers, q).await
}

/// `GET /ui/oidc/status`: whether the login page should offer "Sign in with SSO", and whether it
/// still shows the password form (not with `--oidc-only`), with a username (`--users-file`) or not.
async fn status(State(state): State<AppState>) -> Response {
    let local = !(state.oidc_only && state.ui_password.is_none() && state.users.is_none());
    let providers: Vec<_> = state
        .oidc
        .iter()
        .map(|o| match o.name() {
            Some(n) => {
                serde_json::json!({ "name": n, "label": n, "login": format!("/ui/oidc/{n}/login") })
            }
            None => serde_json::json!({ "name": "", "label": "SSO", "login": "/ui/oidc/login" }),
        })
        .collect();
    Json(serde_json::json!({
        "enabled": !providers.is_empty(),
        "local": local,
        "username": state.users.is_some(),
        "providers": providers,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct LoginQuery {
    return_to: Option<String>,
}

fn failure(status: StatusCode, code: &str, clear_cookie: Option<String>) -> Response {
    // One page for every failure: the reason goes to the log, never to the browser.
    let body = format!(
        "<!doctype html><title>Sign-in failed</title><h1>Sign-in failed</h1><p>Code: {code}</p><p><a href=\"/\">Back to the console</a></p>"
    );
    let mut resp = (status, Html(body)).into_response();
    if let Some(c) = clear_cookie {
        resp.headers_mut()
            .append(header::SET_COOKIE, c.parse().expect("ascii cookie"));
    }
    resp
}

async fn login(
    state: AppState,
    oidc: Option<std::sync::Arc<Oidc>>,
    peer: Peer,
    headers: HeaderMap,
    q: LoginParams,
) -> Response {
    let Some(oidc) = oidc else {
        return (StatusCode::NOT_FOUND, "SSO is not configured").into_response();
    };
    let Ok(Query(q)) = q else {
        return failure(StatusCode::BAD_REQUEST, "request", None);
    };
    let ip = state.client_ip(peer, &headers);
    if state.login_limiter.check(ip, None).is_err() {
        return failure(StatusCode::TOO_MANY_REQUESTS, "throttled", None);
    }
    let Ok(meta) = oidc.metadata(false).await else {
        return failure(StatusCode::SERVICE_UNAVAILABLE, "idp-unavailable", None);
    };
    let Ok(redirect) = RedirectUrl::new(oidc.redirect_uri()) else {
        return failure(StatusCode::SERVICE_UNAVAILABLE, "config", None);
    };
    let client = CoreClient::from_provider_metadata(
        (*meta).clone(),
        ClientId::new(oidc.cfg.client_id.clone()),
        oidc.cfg.client_secret.clone().map(ClientSecret::new),
    )
    .set_redirect_uri(redirect);
    let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
    let mut req = client
        .authorize_url(
            CoreAuthenticationFlow::AuthorizationCode,
            CsrfToken::new_random,
            Nonce::new_random,
        )
        .set_pkce_challenge(challenge);
    for scope in oidc.cfg.scopes.iter().filter(|s| *s != "openid") {
        req = req.add_scope(Scope::new(scope.clone()));
    }
    let (url, csrf, nonce) = req.url();
    let sealed = oidc.seal(&Pending {
        state: csrf.secret().clone(),
        nonce: nonce.secret().clone(),
        verifier: verifier.secret().clone(),
        return_to: safe_return_to(q.return_to.as_deref().unwrap_or("/")),
        provider: oidc.cfg.name.clone().unwrap_or_default(),
        exp: unix_now() + LOGIN_TTL.as_secs(),
    });
    let mut resp = Redirect::to(url.as_str()).into_response();
    resp.headers_mut().append(
        header::SET_COOKIE,
        oidc.cookie(&sealed, LOGIN_TTL.as_secs())
            .parse()
            .expect("ascii cookie"),
    );
    resp
}

#[derive(Deserialize)]
struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
    iss: Option<String>,
}

fn cookie_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|kv| kv.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v)
}

async fn callback(
    state: AppState,
    oidc: Option<std::sync::Arc<Oidc>>,
    peer: Peer,
    headers: HeaderMap,
    q: CallbackParams,
) -> Response {
    let Some(oidc) = oidc else {
        return (StatusCode::NOT_FOUND, "SSO is not configured").into_response();
    };
    let Ok(Query(q)) = q else {
        return failure(StatusCode::BAD_REQUEST, "request", Some(oidc.cookie("", 0)));
    };
    let ip = state.client_ip(peer, &headers);
    // Every outcome below deletes the login cookie: it is single use.
    let clear = Some(oidc.cookie("", 0));
    if state.login_limiter.check(ip, None).is_err() {
        return failure(StatusCode::TOO_MANY_REQUESTS, "throttled", clear);
    }
    let fail = |status, code: &str, why: &str| {
        // A failed callback costs a second token, so guessing is slower than signing in.
        let _ = state.login_limiter.check(ip, None);
        tracing::warn!(
            provider = oidc.cfg.name.as_deref().unwrap_or(""),
            code,
            why,
            "SSO sign-in refused"
        );
        failure(status, code, clear.clone())
    };

    let Some(pending) = cookie_value(&headers, oidc.cookie_name).and_then(|v| oidc.open(v)) else {
        return fail(
            StatusCode::BAD_REQUEST,
            "request",
            "missing or invalid login cookie",
        );
    };
    // Mix-up defence (T25): the login started at this very provider, or it is refused.
    if pending.provider != oidc.cfg.name.as_deref().unwrap_or_default() {
        return fail(
            StatusCode::BAD_REQUEST,
            "request",
            "login started at another provider",
        );
    }
    if let Some(e) = &q.error {
        // The provider's own refusal (e.g. the user said no); the text is not echoed.
        return fail(
            StatusCode::UNAUTHORIZED,
            "idp-error",
            &format!("provider returned error {e:?}")
                .chars()
                .take(120)
                .collect::<String>(),
        );
    }
    let (Some(code), Some(got_state)) = (q.code, q.state) else {
        return fail(StatusCode::BAD_REQUEST, "request", "no code or state");
    };
    if !wayhouse_http::token_eq(&got_state, &pending.state) {
        return fail(StatusCode::BAD_REQUEST, "request", "state mismatch");
    }
    if q.iss.as_deref().is_some_and(|iss| iss != oidc.cfg.issuer) {
        return fail(
            StatusCode::BAD_REQUEST,
            "request",
            "issuer in the callback differs",
        );
    }
    if !oidc.take_exchange() {
        return fail(
            StatusCode::TOO_MANY_REQUESTS,
            "throttled",
            "exchange ceiling",
        );
    }
    let Ok(meta) = oidc.metadata(false).await else {
        return fail(
            StatusCode::SERVICE_UNAVAILABLE,
            "idp-unavailable",
            "no metadata",
        );
    };

    let allow = oidc.cfg.allow_insecure_loopback;
    let call = |req: HttpRequest| fetch(oidc.http.clone(), allow, req);
    let Ok(redirect) = RedirectUrl::new(oidc.redirect_uri()) else {
        return fail(StatusCode::SERVICE_UNAVAILABLE, "config", "redirect uri");
    };
    let client = CoreClient::from_provider_metadata(
        (*meta).clone(),
        ClientId::new(oidc.cfg.client_id.clone()),
        oidc.cfg.client_secret.clone().map(ClientSecret::new),
    )
    .set_redirect_uri(redirect);
    let Ok(exchange) = client.exchange_code(AuthorizationCode::new(code)) else {
        return fail(
            StatusCode::SERVICE_UNAVAILABLE,
            "idp-unavailable",
            "no token endpoint",
        );
    };
    let tokens = match exchange
        .set_pkce_verifier(PkceCodeVerifier::new(pending.verifier.clone()))
        .request_async(&call)
        .await
    {
        Ok(t) => t,
        Err(e) => return fail(StatusCode::UNAUTHORIZED, "token", &e.to_string()),
    };
    let Some(id_token) = openidconnect::TokenResponse::id_token(&tokens) else {
        return fail(
            StatusCode::UNAUTHORIZED,
            "token",
            "no id_token in the answer",
        );
    };

    let nonce = Nonce::new(pending.nonce.clone());
    let mut verified = id_token
        .claims(&oidc.verifier(&meta), &nonce)
        .map(|c| c.subject().to_string());
    if matches!(
        &verified,
        Err(openidconnect::ClaimsVerificationError::SignatureVerification(_))
    ) {
        // The provider may have rotated its keys: one fresh copy, at most every few minutes.
        if let Ok(fresh) = oidc.metadata(true).await {
            verified = id_token
                .claims(&oidc.verifier(&fresh), &nonce)
                .map(|c| c.subject().to_string());
        }
    }
    let subject = match verified {
        Ok(s) => s,
        Err(e) => return fail(StatusCode::UNAUTHORIZED, "token", &e.to_string()),
    };
    // The signature covers the payload, so reading the (already verified) JWT's own claims is safe.
    let raw_jwt = serde_json::to_value(id_token)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string));
    let payload = raw_jwt
        .as_deref()
        .and_then(|jwt| jwt.split('.').nth(1).map(str::to_string))
        .and_then(|p| URL_SAFE_NO_PAD.decode(p).ok())
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok());
    let Some(payload) = payload else {
        return fail(StatusCode::UNAUTHORIZED, "token", "unreadable claims");
    };
    // The crate leaves `azp` alone; a token issued to another party is not for us.
    if payload
        .get("azp")
        .is_some_and(|a| a.as_str() != Some(oidc.cfg.client_id.as_str()))
    {
        return fail(StatusCode::UNAUTHORIZED, "token", "azp is another client");
    }
    let mut payload = payload;
    // D5B: groups (or the display name) not in the ID token may be at the UserInfo endpoint.
    let groups_missing = payload.get(&oidc.cfg.groups_claim).is_none();
    if (groups_missing || payload.get(&oidc.cfg.display_claim).is_none())
        && meta.userinfo_endpoint().is_some()
    {
        let access = openidconnect::OAuth2TokenResponse::access_token(&tokens)
            .secret()
            .clone();
        match oidc.userinfo(&meta, &access, &subject).await {
            Ok(info) => oidc.merge_userinfo(&mut payload, &info),
            Err((true, why)) => return fail(StatusCode::UNAUTHORIZED, "userinfo", why),
            Err((false, why)) if groups_missing => {
                return fail(StatusCode::SERVICE_UNAVAILABLE, "userinfo", why)
            }
            Err((false, why)) => tracing::info!(reason = why, "UserInfo skipped"),
        }
    }
    drop(tokens); // the access token is not needed again
    let (role, username) = match oidc.map_claims(&payload, &subject) {
        Ok(x) => x,
        Err(code) => return fail(StatusCode::FORBIDDEN, code, "no mapped group"),
    };
    let Some(role) = oidc.allow(&payload, &subject, role) else {
        return fail(StatusCode::FORBIDDEN, "role", "not in the allow-file");
    };

    let session = Session {
        role,
        username: Some(username.clone()),
    };
    let info = crate::session::SsoInfo {
        provider: oidc.cfg.name.clone().unwrap_or_default(),
        subject: format!("{}|{subject}", oidc.cfg.issuer),
        sealed: raw_jwt.as_deref().and_then(|j| oidc.seal_id_token(j)),
    };
    let id = match state
        .sessions
        .start_sso(session, oidc.session_max_age(), info)
        .await
    {
        Ok(id) => id,
        Err(crate::session_shared::CreateError::Full) => {
            return fail(
                StatusCode::SERVICE_UNAVAILABLE,
                "busy",
                "session store full of higher-role sessions",
            )
        }
        Err(crate::session_shared::CreateError::Unavailable) => {
            return fail(
                StatusCode::SERVICE_UNAVAILABLE,
                "busy",
                "session store unavailable",
            )
        }
    };
    tracing::info!(user = %username, ?role, issuer = %oidc.cfg.issuer, subject = %subject, "SSO sign-in");
    let max_age = oidc.session_max_age().min(state.sessions.limits().max_age);
    let mut resp = Redirect::to(&pending.return_to).into_response();
    resp.headers_mut().append(
        header::SET_COOKIE,
        session_cookie(&state, &oidc, &id, max_age)
            .parse()
            .expect("ascii cookie"),
    );
    resp.headers_mut().append(
        header::SET_COOKIE,
        oidc.cookie("", 0).parse().expect("ascii cookie"),
    );
    resp
}

/// The session cookie for an SSO sign-in: `Secure` whenever the public URL is https, also
/// behind a proxy that ends the TLS, where this process cannot tell from its own listener.
fn session_cookie(state: &AppState, oidc: &Oidc, id: &str, max_age: Duration) -> String {
    let mut cookie = crate::api::session_cookie(state, id, max_age);
    if oidc.secure && !state.secure_cookie {
        cookie.push_str("; Secure");
    }
    cookie
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn return_to_stays_on_this_site() {
        for ok in ["/", "/fleet", "/a/b?x=1#h"] {
            assert_eq!(safe_return_to(ok), ok);
        }
        for bad in [
            "//evil.example",
            "https://evil.example",
            "/\\evil",
            "evil",
            "",
            "/a\nb",
        ] {
            assert_eq!(safe_return_to(bad), "/", "{bad:?}");
        }
    }

    fn cfg() -> OidcConfig {
        OidcConfig {
            name: None,
            issuer: "https://auth.example.com".into(),
            client_id: "c".into(),
            client_secret: None,
            scopes: vec![],
            public_url: "https://ui.example.com".into(),
            groups_claim: "groups".into(),
            role_map: vec![(Role::Admin, "g".into())],
            display_claim: "preferred_username".into(),
            session_max_age: Duration::from_secs(60),
            clock_skew: Duration::from_secs(60),
            allow_insecure_loopback: false,
            state_keys: vec![],
            allow_file: None,
        }
    }

    /// An `Oidc` whose provider cannot be reached (a private address is refused before any connection) but which already
    /// holds a copy of its settings loaded `age` ago, last tried `since_attempt` ago.
    async fn holding_a_copy(age: Duration, since_attempt: Duration) -> Option<Oidc> {
        let meta: CoreProviderMetadata = serde_json::from_value(serde_json::json!({
            "issuer": "https://idp.invalid",
            "authorization_endpoint": "https://idp.invalid/auth",
            "jwks_uri": "https://idp.invalid/jwks",
            "response_types_supported": ["code"],
            "subject_types_supported": ["public"],
            "id_token_signing_alg_values_supported": ["EdDSA"],
        }))
        .unwrap();
        let mut c = cfg();
        c.issuer = "https://127.0.0.1".into(); // refused before any connection or DNS lookup
        let o = Oidc::new(c).with_refresh_gap(Duration::from_secs(300));
        let now = Instant::now();
        let (loaded, tried) = (now.checked_sub(age)?, now.checked_sub(since_attempt)?);
        let mut g = o.loaded.lock().await;
        g.meta = Some(std::sync::Arc::new(meta));
        g.loaded_at = Some(loaded);
        g.last_attempt = Some(tried);
        drop(g);
        Some(o)
    }

    #[tokio::test]
    async fn a_two_hour_old_copy_is_served_when_the_refresh_fails() {
        // T4: past the hour a refresh is tried; the provider is down, so the old copy stays.
        let Some(o) = holding_a_copy(Duration::from_secs(2 * 3600), Duration::from_secs(400)).await
        else {
            return; // the clock is too young to look back
        };
        assert!(o.metadata(false).await.is_ok());
        let tried = o.loaded.lock().await.last_attempt.unwrap();
        assert!(
            tried.elapsed() < Duration::from_secs(60),
            "a refresh was tried"
        );
    }

    #[tokio::test]
    async fn after_a_day_the_provider_is_retried_every_ten_seconds() {
        // The copy is no longer served, and the five minute gap no longer applies.
        let Some(o) = holding_a_copy(
            STALE_LIMIT + Duration::from_secs(60),
            Duration::from_secs(11),
        )
        .await
        else {
            return;
        };
        assert!(o.metadata(false).await.is_err());
        let tried = o.loaded.lock().await.last_attempt.unwrap();
        assert!(
            tried.elapsed() < Duration::from_secs(5),
            "tried again after 11 s"
        );
        // Right after a try, the next one waits.
        assert!(o.metadata(false).await.is_err());
        assert!(
            o.loaded.lock().await.last_attempt.unwrap() == tried,
            "not again at once"
        );
    }

    #[tokio::test]
    async fn sign_ins_do_not_queue_behind_a_provider_that_never_answers() {
        // Takes connections and says nothing, so each try runs into the 10 s request timeout.
        let dead = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut c = cfg();
        c.issuer = format!("http://{}", dead.local_addr().unwrap());
        c.allow_insecure_loopback = true;
        let o = Oidc::new(c);
        let held = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((s, _)) = dead.accept().await {
                held.push(s);
            }
        });
        let start = Instant::now();
        let (a, b, c) = tokio::join!(o.metadata(false), o.metadata(false), o.metadata(false));
        assert!(a.is_err() && b.is_err() && c.is_err());
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "{:?}",
            start.elapsed()
        );
        held.abort();
    }

    #[tokio::test]
    async fn the_last_good_copy_is_not_served_past_the_stale_limit() {
        let meta: CoreProviderMetadata = serde_json::from_value(serde_json::json!({
            "issuer": "https://idp.invalid",
            "authorization_endpoint": "https://idp.invalid/auth",
            "jwks_uri": "https://idp.invalid/jwks",
            "response_types_supported": ["code"],
            "subject_types_supported": ["public"],
            "id_token_signing_alg_values_supported": ["EdDSA"],
        }))
        .unwrap();
        let o = Oidc::new(cfg()).with_refresh_gap(Duration::from_secs(300));
        let now = Instant::now();
        let day = |extra: u64| now.checked_sub(STALE_LIMIT + Duration::from_secs(extra));
        let (Some(old), Some(just_tried)) = (day(60), now.checked_sub(Duration::from_secs(5)))
        else {
            return; // the clock is too young to look back a day
        };
        {
            let mut g = o.loaded.lock().await;
            g.meta = Some(std::sync::Arc::new(meta));
            g.loaded_at = Some(old);
            g.last_attempt = Some(just_tried);
        }
        // A refresh was tried five seconds ago (so "too soon" for another), and the copy is over a
        // day old: it is not served, the sign-in sees the provider as unavailable.
        assert!(o.metadata(false).await.is_err());
    }

    #[test]
    fn an_expired_login_cookie_does_not_open() {
        // T11: sealed correctly, but past its ten minutes.
        let o = Oidc::new(cfg());
        let mut p = Pending {
            state: "s".into(),
            nonce: "n".into(),
            verifier: "v".into(),
            return_to: "/".into(),
            provider: String::new(),
            exp: unix_now() + 60,
        };
        assert!(o.open(&o.seal(&p)).is_some());
        p.exp = unix_now() - 1;
        assert!(o.open(&o.seal(&p)).is_none());
    }

    #[test]
    fn an_id_token_sealed_for_logout_never_opens_as_a_login_cookie() {
        let o = Oidc::new(cfg());
        let sealed = o.seal_id_token("a.b.c").unwrap();
        assert!(o.open(&sealed).is_none());
        assert_eq!(o.open_bytes(ID_TOKEN_AAD, &sealed).unwrap(), b"a.b.c");
        assert!(o.open_bytes(b"other", &sealed).is_none());
    }

    #[test]
    fn startup_rules() {
        assert!(cfg().validate(true, false).is_ok());
        assert!(
            cfg().validate(false, true).is_ok(),
            "--oidc-only is the explicit opt-in"
        );
        assert!(
            cfg().validate(false, false).is_err(),
            "no local login without --oidc-only"
        );
        let mut c = cfg();
        c.public_url = "http://ui.example.com".into();
        assert!(
            c.validate(true, false).is_err(),
            "an http public URL drops the cookie flags"
        );
        c.public_url = "http://localhost:9903".into();
        assert!(
            c.validate(true, false).is_ok(),
            "loopback is allowed for development"
        );
        let mut c = cfg();
        c.issuer = "http://127.0.0.1:1".into();
        assert!(
            c.validate(true, false).is_err(),
            "http issuer needs the explicit flag"
        );
        c.allow_insecure_loopback = true;
        assert!(c.validate(true, false).is_ok());
        c.issuer = "http://idp.example.com".into();
        assert!(c.validate(true, false).is_err(), "never http off loopback");
        let mut c = cfg();
        c.role_map.clear();
        assert!(
            c.validate(true, false).is_err(),
            "an empty role map would deny everyone"
        );
    }

    #[test]
    fn the_role_map_flag_parses_and_rejects_nonsense() {
        let ok = parse_role_map(&["admin=a".into(), "viewer=v".into(), "viewer=w".into()]).unwrap();
        assert_eq!(ok.len(), 3);
        for bad in ["admin", "root=x", "admin="] {
            assert!(parse_role_map(&[bad.into()]).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_short_state_key_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let short = dir.path().join("short");
        std::fs::write(&short, b"too short").unwrap();
        assert!(load_state_keys(&[short]).is_err());
        let ok = dir.path().join("ok");
        std::fs::write(&ok, [7u8; 32]).unwrap();
        assert_eq!(load_state_keys(&[ok]).unwrap().len(), 1);
    }

    #[test]
    fn endpoints_must_be_public_and_the_dev_flag_only_adds_loopback() {
        let u = |s: &str| openidconnect::url::Url::parse(s).unwrap();
        for bad in [
            "https://169.254.169.254/jwks",
            "https://10.0.0.5/token",
            "http://idp.example.com/x",
            "https://[::1]/x",
        ] {
            assert!(endpoint_refusal(&u(bad), false).is_some(), "{bad}");
        }
        assert!(endpoint_refusal(&u("https://idp.example.com/x"), false).is_none());
        assert!(endpoint_refusal(&u("http://127.0.0.1:9/x"), true).is_none());
        for bad in [
            "http://169.254.169.254/x",
            "https://10.0.0.5/x",
            "https://idp.example.com/x",
        ] {
            assert!(
                endpoint_refusal(&u(bad), true).is_some(),
                "{bad} with the dev flag"
            );
        }
    }

    #[test]
    fn display_names_are_prefixed_and_header_safe() {
        assert_eq!(display_name(None, "alice"), "sso:alice");
        assert_eq!(display_name(None, "a\r\nb"), "sso:a??b");
        assert_eq!(display_name(None, &"x".repeat(500)).len(), 4 + MAX_DISPLAY);
        assert_eq!(display_name(Some("corp"), "alice"), "sso:corp:alice");
        assert!(valid_provider_name("corp-2") && !valid_provider_name("Corp"));
        assert!(
            !valid_provider_name("") && !valid_provider_name("a/b") && !valid_provider_name("-x")
        );
    }
}
