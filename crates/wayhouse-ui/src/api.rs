//! `POST /ui/login` / `POST /ui/logout` / `GET /ui/session` (slice 11b) —
//! the browser's own session-cookie auth. Wholly separate from every
//! machine-to-machine bearer token this fleet uses (`wayhouse-controller`'s /
//! `wayhouse-aggregator`'s `--auth-token`, `--instance-token`,
//! `--aggregator-token`, `settings.admin.auth_token`) — `wayhouse-ui` is the only
//! thing that ever holds those, on the browser's behalf (`docs/10` "The
//! admin GUI").
//!
//! Phase 12 slice 8 (`docs/10` "RBAC and audit (design)") adds
//! multi-operator accounts on top of the single shared `--ui-password`:
//! `--users-file` (`crate::users`) maps a login to one of three
//! [`crate::role::Role`]s, enforced per route group by
//! [`crate::auth::check_role`]. **`--ui-password` is kept, not replaced** —
//! the one place this codebase's usual "clean break over compat shim"
//! pre-1.0 stance doesn't apply: forcing every existing single-operator
//! deployment to mint a `users-file` for one identity is pure friction with
//! no correctness upside, since RBAC only matters once there's more than
//! one identity to distinguish. A legacy `--ui-password` session is
//! implicitly `Role::Admin`; with neither configured, the UI is fully open
//! (also implicitly `Admin`), matching every other optional-auth surface in
//! this fleet.

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use wayhouse_http::rotating::Token;

use axum::extract::{Query, Request, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::login_limit::{LoginLimiter, LoginLimits};
use crate::role::Role;
use crate::session::{Session, SessionLimits, SessionStore};
use crate::users::UserRecord;

/// The cookie the browser holds. `HttpOnly` (never readable from JS) +
/// `SameSite=Lax`, plus `Secure` when this process serves HTTPS itself
/// ([`AppState::secure_cookie`]), and on an SSO sign-in whose public URL is https. Otherwise,
/// behind a TLS-terminating proxy the UI sees plain HTTP and leaves it off — set it at the
/// proxy there (docs/12).
pub const SESSION_COOKIE: &str = "wayhouse_ui_session";

/// Where `crate::aggregator_proxy` sends its calls, and the bearer token it
/// presents there — a separate secret from `wayhouse-controller`'s (`docs/10`:
/// `wayhouse-ui` holds each service's own credential, never conflates them).
#[derive(Clone)]
pub struct AggregatorTarget {
    pub base_url: String,
    pub token: Token,
}

/// Where `crate::controller_proxy` sends its calls, and the bearer token it
/// presents there — a separate secret from `wayhouse-aggregator`'s, same
/// reasoning as [`AggregatorTarget`].
#[derive(Clone)]
pub struct ControllerTarget {
    pub base_url: String,
    pub token: Token,
}

#[derive(Clone)]
pub struct AppState {
    /// Legacy single-shared-secret mode — see the module doc. Mutually
    /// exclusive with `users` (`main.rs` rejects both being set).
    pub ui_password: Token,
    /// `--users-file` mode, keyed by username. `None` means "not in
    /// multi-user mode" (either `ui_password` mode, or fully open).
    pub users: Option<Arc<HashMap<String, UserRecord>>>,
    pub sessions: Arc<SessionStore>,
    /// Shared client for proxying out to the aggregator (slice 11c) and the
    /// controller (slice 11e). Cheap to clone (an `Arc` internally), reuses
    /// connections.
    pub http: reqwest::Client,
    pub aggregator: Option<AggregatorTarget>,
    pub controller: Option<ControllerTarget>,
    /// A file-config proxy's admin API (`--proxy-url`): where the config editor reads and writes
    /// when there is no controller (`GET`/`PUT /config/file`, `/config/schema`, `/config/validate`).
    pub proxy_admin: Option<ControllerTarget>,
    /// `wayhouse-web-sync`'s metrics endpoint, for the Web sites page ([`crate::web_sync_api`]).
    pub web_sync: Option<crate::web_sync_api::WebSyncTarget>,
    /// The live bridge to the aggregator's `/fleet/subscribe` feed
    /// ([`crate::fleet_feed`], slice 11d) — `None` when no aggregator is
    /// configured at all, same as `aggregator` being `None`.
    pub fleet_feed: Option<std::sync::Arc<crate::fleet_feed::FleetFeed>>,
    /// Mark the session cookie `Secure` — set exactly when this UI serves HTTPS
    /// itself (`--tls-cert`); on plain HTTP a browser would drop such a cookie.
    pub secure_cookie: bool,
    /// How often an open `/ws/fleet` socket re-validates its session
    /// ([`crate::ws`]); it is also checked before every outgoing message.
    pub ws_session_recheck: Duration,
    /// Throttles `POST /ui/login` per client address and per username.
    pub login_limiter: Arc<LoginLimiter>,
    /// Reverse proxies whose `X-Forwarded-For` the login throttle believes
    /// ([`crate::login_limit::client_ip`]); empty means the socket peer is the client.
    pub trusted_proxies: Arc<Vec<crate::login_limit::TrustedProxy>>,
    /// Bounds concurrent Argon2 verifications, so a flood of logins can't
    /// occupy every blocking thread.
    pub verify_permits: Arc<tokio::sync::Semaphore>,
    /// Sniffer registries the operator can install from ([`crate::registry_api`]).
    pub registries: Arc<crate::registries::Registries>,
    /// Whether `registries` is backed by a file (`--registries-file`); `false` means
    /// changes are lost on restart, which the Sniffers page says.
    pub registries_persistent: bool,
    pub registry_client: crate::registry_client::RegistryClient,
    /// The daily release-feed check; `None` in tests and when the feed is off.
    pub release_watch: Option<Arc<crate::release_watch::ReleaseWatch>>,
    /// Refuse any request whose `Host` is not a loopback name or address
    /// ([`crate::origin_guard`]): DNS-rebinding protection for the open-mode UI.
    pub loopback_host_only: bool,
    /// One permit per open `/ws/fleet` socket ([`crate::ws`]).
    pub ws_slots: Arc<tokio::sync::Semaphore>,
    /// `--settings-dir`: where the programs' process-flag files live ([`crate::process_api`]).
    pub settings_dir: Option<Arc<PathBuf>>,
    /// Single sign-on ([`crate::oidc`]); `None` when `--oidc-issuer` is not set.
    /// The SSO providers: one set with the plain `--oidc-*` flags, or several named ones.
    pub oidc: Vec<Arc<crate::oidc::Oidc>>,
    /// With SSO on and no local login configured (`--oidc-only`), `POST /ui/login` is refused.
    pub oidc_only: bool,
}

/// Longest username accepted at login; longer is rejected before any
/// bookkeeping.
const MAX_USERNAME_BYTES: usize = 256;

/// Concurrent Argon2 verifications allowed at once.
const MAX_CONCURRENT_VERIFIES: usize = 4;

impl AppState {
    pub fn new(ui_password: Token) -> Self {
        AppState {
            ui_password,
            users: None,
            sessions: Arc::new(SessionStore::new()),
            // Deadlines on the proxied calls: a hung upstream must not pin a
            // handler (and its session) forever.
            http: wayhouse_http::builder()
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(60))
                .build()
                .expect("the extra roots were validated by init_ca_file, so the client builds"),
            aggregator: None,
            controller: None,
            proxy_admin: None,
            web_sync: None,
            fleet_feed: None,
            secure_cookie: false,
            ws_session_recheck: Duration::from_secs(30),
            login_limiter: Arc::new(LoginLimiter::default()),
            trusted_proxies: Arc::new(Vec::new()),
            verify_permits: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_VERIFIES)),
            registries: Arc::new(
                crate::registries::Registries::load(None, true)
                    .expect("no file to read, so loading cannot fail"),
            ),
            registries_persistent: false,
            registry_client: crate::registry_client::RegistryClient::new(),
            release_watch: None,
            loopback_host_only: false,
            ws_slots: Arc::new(tokio::sync::Semaphore::new(crate::ws::DEFAULT_MAX_SOCKETS)),
            settings_dir: None,
            oidc: Vec::new(),
            oidc_only: false,
        }
    }

    /// The SSO provider called `name` (`None`: the one set with the plain flags).
    pub fn oidc_named(&self, name: Option<&str>) -> Option<Arc<crate::oidc::Oidc>> {
        self.oidc.iter().find(|o| o.name() == name).cloned()
    }

    pub fn with_oidc(mut self, oidc: crate::oidc::Oidc, only: bool) -> Self {
        self.oidc.push(Arc::new(oidc));
        self.oidc_only = only;
        self
    }

    /// The client's address for throttling: the forwarded one behind a trusted reverse proxy,
    /// otherwise the socket peer (a harness without a socket shares one key).
    pub(crate) fn client_ip(
        &self,
        peer: Option<axum::Extension<axum::extract::ConnectInfo<wayhouse_http::tls::PeerAddr>>>,
        headers: &axum::http::HeaderMap,
    ) -> IpAddr {
        let peer = peer.map_or(IpAddr::from([0, 0, 0, 0]), |p| (p.0).0 .0.ip());
        let forwarded = if self.trusted_proxies.is_empty() {
            String::new()
        } else {
            headers
                .get_all("x-forwarded-for")
                .iter()
                .filter_map(|v| v.to_str().ok())
                .collect::<Vec<_>>()
                .join(",")
        };
        crate::login_limit::client_ip(peer, Some(&forwarded), &self.trusted_proxies)
    }

    pub fn with_settings_dir(mut self, dir: PathBuf) -> Self {
        self.settings_dir = Some(Arc::new(dir));
        self
    }

    pub fn with_max_ws_connections(mut self, max: usize) -> Self {
        self.ws_slots = Arc::new(tokio::sync::Semaphore::new(max));
        self
    }

    pub fn with_loopback_host_only(mut self, on: bool) -> Self {
        self.loopback_host_only = on;
        self
    }

    pub fn with_registries(
        mut self,
        registries: Arc<crate::registries::Registries>,
        persistent: bool,
    ) -> Self {
        self.registries = registries;
        self.registries_persistent = persistent;
        self
    }

    pub fn with_registry_client(mut self, client: crate::registry_client::RegistryClient) -> Self {
        self.registry_client = client;
        self
    }

    pub fn with_release_watch(mut self, watch: Arc<crate::release_watch::ReleaseWatch>) -> Self {
        self.release_watch = Some(watch);
        self
    }

    pub fn with_session_limits(mut self, limits: SessionLimits) -> Self {
        self.sessions = Arc::new(SessionStore::with_limits(limits));
        self
    }

    /// Keeps SSO sessions in the controller (`--session-store controller`). Needs
    /// [`with_controller`](Self::with_controller) and the session limits set first; sessions
    /// already held here are dropped, so call it at start-up.
    #[must_use]
    pub fn with_shared_sessions(mut self) -> Self {
        let c = self.controller.clone().expect("a controller is configured");
        let limits = self.sessions.limits();
        let shared = crate::session_shared::SharedSessions::new(
            self.http.clone(),
            c.base_url,
            c.token,
            limits.max_sessions,
            limits.idle_timeout,
            limits.max_age,
        );
        self.sessions = Arc::new(SessionStore::with_limits(limits).with_shared(shared));
        self
    }

    pub fn with_login_limits(mut self, limits: LoginLimits) -> Self {
        self.login_limiter = Arc::new(LoginLimiter::new(limits));
        self
    }

    pub fn with_trusted_proxies(mut self, proxies: Vec<crate::login_limit::TrustedProxy>) -> Self {
        self.trusted_proxies = Arc::new(proxies);
        self
    }

    pub fn with_users(mut self, users: HashMap<String, UserRecord>) -> Self {
        self.users = Some(Arc::new(users));
        self
    }

    pub fn with_aggregator(mut self, base_url: String, token: Token) -> Self {
        self.aggregator = Some(AggregatorTarget { base_url, token });
        self
    }

    pub fn with_web_sync(mut self, base_url: String, token: Token) -> Self {
        self.web_sync = Some(crate::web_sync_api::WebSyncTarget { base_url, token });
        self
    }

    pub fn with_controller(mut self, base_url: String, token: Token) -> Self {
        self.controller = Some(ControllerTarget { base_url, token });
        self
    }

    pub fn with_proxy_admin(mut self, base_url: String, token: Token) -> Self {
        self.proxy_admin = Some(ControllerTarget { base_url, token });
        self
    }

    pub fn with_secure_cookie(mut self, secure: bool) -> Self {
        self.secure_cookie = secure;
        self
    }

    pub fn with_ws_session_recheck(mut self, every: Duration) -> Self {
        self.ws_session_recheck = every;
        self
    }

    pub fn with_fleet_feed(mut self, feed: std::sync::Arc<crate::fleet_feed::FleetFeed>) -> Self {
        self.fleet_feed = Some(feed);
        self
    }

    /// `false` means every request is treated as an anonymous `Role::Admin`
    /// (`crate::auth::check_role`) — the fully-open posture every other
    /// optional-auth surface in this fleet has with no token configured.
    pub fn auth_configured(&self) -> bool {
        self.ui_password.is_some() || self.users.is_some() || !self.oidc.is_empty()
    }
}

/// `/ui/login` and `/ui/logout` must be reachable *without* a session (that
/// would be circular). Everything else is gated by
/// [`crate::auth::check_role`] at one of three levels: `Viewer`
/// (`/ui/session`, every read), `Operator` (the phase-5 intent verbs,
/// `crate::aggregator_proxy::operator_router`), `Admin` (config
/// submit/rollback/promote, `crate::controller_proxy::admin_router`). Each
/// level gets its own `route_layer` on its own sub-router before merging,
/// rather than one shared gate — `route_layer` only applies to routes
/// already added to the `Router` it's called on, so this is the natural way
/// to give three route groups three different minimums without any
/// ordering subtlety between stacked layers.
pub fn router(state: AppState) -> Router {
    macro_rules! role_layer {
        ($min:expr) => {
            axum::middleware::from_fn_with_state(
                state.clone(),
                move |State(s): State<AppState>, req: Request, next: axum::middleware::Next| async move {
                    crate::auth::check_role(s, req, next, $min).await
                },
            )
        };
    }

    let viewer = Router::new()
        .route("/ui/session", get(session_status))
        .route("/api/release", get(release_status))
        .route("/openapi.json", get(openapi_json))
        .merge(crate::aggregator_proxy::viewer_router())
        .merge(crate::controller_proxy::viewer_router())
        .merge(crate::ui_data_proxy::viewer_router())
        .merge(crate::registry_api::viewer_router())
        .merge(crate::plugin_registry_api::viewer_router())
        .merge(crate::process_api::viewer_router())
        .merge(crate::web_sync_api::viewer_router())
        .merge(crate::ws::router())
        .route_layer(role_layer!(Role::Viewer));

    let operator = crate::aggregator_proxy::operator_router()
        .merge(crate::ui_data_proxy::operator_router())
        .merge(crate::registry_api::operator_router())
        .route_layer(role_layer!(Role::Operator));

    let admin = crate::controller_proxy::admin_router()
        .merge(crate::plugin_registry_api::admin_router())
        .merge(crate::process_api::admin_router())
        .merge(crate::ui_data_proxy::admin_router())
        .merge(crate::registry_api::admin_router())
        .route("/ui/sessions", delete(end_user_sessions))
        .route_layer(role_layer!(Role::Admin));

    Router::new()
        .route("/ui/login", post(login))
        .route("/ui/logout", post(logout))
        .merge(crate::oidc::router())
        .merge(viewer)
        .merge(operator)
        .merge(admin)
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            crate::origin_guard::origin_guard,
        ))
        .with_state(state)
}

#[derive(Deserialize)]
struct LoginRequest {
    /// Required in `--users-file` mode; ignored in legacy `--ui-password`
    /// mode (there's only ever one identity there).
    #[serde(default)]
    username: Option<String>,
    password: String,
}

#[derive(Serialize)]
struct ErrorResponse {
    error: String,
}

/// `POST /ui/login {"username": "...", "password": "..."}` (`username`
/// omitted in legacy mode) — issues a session cookie on success. With
/// neither `--users-file` nor `--ui-password` configured, login always
/// succeeds (the UI is open) but still issues an (anonymous, `Admin`)
/// session, so `check_role` behaves uniformly either way rather than
/// needing a special case.
async fn login(
    State(state): State<AppState>,
    // `ConnectInfo` as an `Extension` so a missing one (no real socket,
    // as in tests) is `None` rather than a rejection.
    peer: Option<axum::Extension<axum::extract::ConnectInfo<wayhouse_http::tls::PeerAddr>>>,
    headers: axum::http::HeaderMap,
    Json(req): Json<LoginRequest>,
) -> Response {
    let ip = state.client_ip(peer, &headers);
    // With SSO as the only login there is no local credential to check; without this guard the
    // "nothing configured" branch below would hand out admin sessions.
    if state.oidc_only && state.ui_password.is_none() && state.users.is_none() {
        return (StatusCode::NOT_FOUND, "local login is off").into_response();
    }
    // Throttle before any password work. In legacy/open mode there is no
    // username, so only the per-address bucket applies.
    // Every name, real or not, is delayed in one of a fixed set of hashed
    // username slots: the throttle answers identically for both, so it is no
    // account-existence oracle, and the limiter's memory stays bounded.
    let username = state.users.as_ref().and(req.username.as_deref());
    // Usernames key the limiter's map, so bound their size (no real
    // username comes close).
    if req
        .username
        .as_deref()
        .is_some_and(|u| u.len() > MAX_USERNAME_BYTES)
    {
        return bad_credentials();
    }
    if let Err(wait) = state.login_limiter.check(ip, username) {
        return too_many_attempts(wait);
    }

    if let Some(users) = &state.users {
        let Some(username) = req.username.as_deref() else {
            return bad_credentials();
        };
        let user = users.get(username).cloned();
        let password = req.password;
        let Ok(_permit) = state.verify_permits.clone().acquire_owned().await else {
            return bad_credentials();
        };
        let verified = tokio::task::spawn_blocking(move || match user {
            Some(user) => crate::users::verify_password(&user.password_hash, &password)
                .then_some((user.role, user.username)),
            None => {
                // Same Argon2 cost as a known user, so timing doesn't reveal
                // which usernames exist.
                crate::users::verify_against_dummy(&password);
                None
            }
        })
        .await
        .ok()
        .flatten();
        return match verified {
            Some((role, username)) => {
                // A correct password clears the username's delay, so a
                // legitimate user is not slowed by their own logins.
                state.login_limiter.forgive_username(ip, &username);
                note_break_glass(&state, Some(&username));
                issue_session(
                    &state,
                    Session {
                        role,
                        username: Some(username),
                    },
                )
            }
            None => bad_credentials(),
        };
    }

    match state.ui_password.as_deref() {
        // Only the newest password: a person has no reload to wait for, as a program does.
        Some(expected) if !expected.is_current(&req.password) => bad_credentials(),
        _ => {
            note_break_glass(&state, None);
            issue_session(
                &state,
                Session {
                    role: Role::Admin,
                    username: None,
                },
            )
        }
    }
}

/// With SSO on, a password login is the break-glass path: make it visible in audit review.
fn note_break_glass(state: &AppState, user: Option<&str>) {
    if !state.oidc.is_empty() {
        tracing::warn!(user, "break-glass login (password) while SSO is configured");
    }
}

fn too_many_attempts(wait: std::time::Duration) -> Response {
    let secs = wait.as_secs() + 1;
    (
        StatusCode::TOO_MANY_REQUESTS,
        [(header::RETRY_AFTER, secs.to_string())],
        Json(ErrorResponse {
            error: "too many login attempts, try again later".into(),
        }),
    )
        .into_response()
}

fn bad_credentials() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(ErrorResponse {
            error: "wrong username or password".into(),
        }),
    )
        .into_response()
}

fn issue_session(state: &AppState, session: Session) -> Response {
    let Some(id) = state.sessions.try_create(session) else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "too many higher-privileged sessions are open; try again later",
        )
            .into_response();
    };
    let cookie = session_cookie(state, &id, state.sessions.limits().max_age);
    (StatusCode::OK, [(header::SET_COOKIE, cookie)], "ok").into_response()
}

/// The `Set-Cookie` value that hands the browser session `id`.
pub(crate) fn session_cookie(state: &AppState, id: &str, max_age: Duration) -> String {
    format!(
        "{SESSION_COOKIE}={id}; HttpOnly; Path=/; SameSite=Lax; Max-Age={}{}",
        max_age.as_secs(),
        secure_attr(state)
    )
}

fn secure_attr(state: &AppState) -> &'static str {
    if state.secure_cookie {
        "; Secure"
    } else {
        ""
    }
}

#[derive(Deserialize)]
struct UserQuery {
    username: String,
}

/// `DELETE /ui/sessions?username=<audit name>` — signs one person out everywhere. It does not
/// stop them signing in again; that is the allow-file, the group or the users file.
async fn end_user_sessions(
    State(state): State<AppState>,
    axum::Extension(crate::auth::Actor(by)): axum::Extension<crate::auth::Actor>,
    Query(q): Query<UserQuery>,
) -> Response {
    let ended = state.sessions.revoke_user(&q.username).await;
    tracing::warn!(
        user = q.username,
        actor = by.as_deref().unwrap_or("-"),
        ?ended,
        "ending sessions"
    );
    match ended {
        Some(n) => Json(serde_json::json!({ "ended": n })).into_response(),
        None => (
            StatusCode::BAD_GATEWAY,
            Json(ErrorResponse {
                error: "the controller could not end the shared sessions; try again".into(),
            }),
        )
            .into_response(),
    }
}

/// `POST /ui/logout` — revokes the session named by the request's cookie, if
/// any, and tells the browser to drop it. Never gated: logging out an
/// already-invalid/missing session is a no-op, not an error. For an SSO session whose provider
/// has an `end_session_endpoint` the answer is `{"redirect": <url>}`, where the page sends the
/// browser to end the provider's session too (the target is built here, never from the request).
async fn logout(State(state): State<AppState>, req: Request) -> Response {
    let mut redirect = None;
    if let Some(id) = session_id_from(&req) {
        // One task, so a browser that disconnects mid-way cannot leave the session alive: it
        // reads what the session remembers (bounded, so a slow controller cannot hold the
        // revoke back), revokes, then builds the provider address.
        let st = state.clone();
        let done = tokio::spawn(async move {
            let info = tokio::time::timeout(Duration::from_secs(3), st.sessions.sso_info(&id))
                .await
                .ok()
                .flatten();
            st.sessions.revoke_any(&id).await;
            let info = info?;
            let provider = (!info.provider.is_empty()).then_some(info.provider.as_str());
            st.oidc_named(provider)?
                .logout_url(info.sealed.as_deref())
                .await
        });
        redirect = done.await.ok().flatten();
    }
    let expire_cookie = format!(
        "{SESSION_COOKIE}=; HttpOnly; Path=/; SameSite=Lax; Max-Age=0{}",
        secure_attr(&state)
    );
    match redirect {
        Some(url) => (
            StatusCode::OK,
            [(header::SET_COOKIE, expire_cookie)],
            Json(serde_json::json!({ "redirect": url })),
        )
            .into_response(),
        None => (StatusCode::OK, [(header::SET_COOKIE, expire_cookie)], "ok").into_response(),
    }
}

/// `GET /ui/session` — gated at `Role::Viewer`; reaching the handler at all
/// means the session was valid (or no auth is configured). Lets the
/// frontend check "am I logged in, and what can I do" on load without a
/// dedicated no-op probe.
async fn session_status(
    axum::Extension(crate::auth::Actor(username)): axum::Extension<crate::auth::Actor>,
    axum::Extension(crate::auth::ActorRole(role)): axum::Extension<crate::auth::ActorRole>,
) -> Response {
    (
        StatusCode::OK,
        Json(serde_json::json!({ "authenticated": true, "username": username, "role": role })),
    )
        .into_response()
}

/// `GET /api/release`: the version this backend runs and the newest stable release the signed
/// feed knows of (`crate::release_watch`). Any signed-in role may read it.
async fn release_status(State(state): State<AppState>) -> Response {
    let status = match &state.release_watch {
        Some(w) => w.status(),
        None => crate::release_watch::ReleaseWatch::new(env!("CARGO_PKG_VERSION"), None).status(),
    };
    (StatusCode::OK, Json(status)).into_response()
}

/// `GET /openapi.json`: the OpenAPI description of this API.
async fn openapi_json() -> Response {
    (StatusCode::OK, Json(crate::openapi::openapi_json())).into_response()
}

/// Extracts the session id from the `Cookie` header(s), if present. Shared by
/// [`logout`] and [`crate::auth::check_role`]. Every `cookie` header counts:
/// over HTTP/2 a browser may send one per cookie (RFC 9113 §8.2.3).
pub fn session_id_from(req: &Request) -> Option<String> {
    session_id_from_headers(req.headers())
}

/// [`session_id_from`] for a bare header map (the WebSocket upgrade handler
/// has no `Request`).
pub fn session_id_from_headers(headers: &axum::http::HeaderMap) -> Option<String> {
    let prefix = format!("{SESSION_COOKIE}=");
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .map(str::trim)
        .find_map(|part| part.strip_prefix(&prefix).map(str::to_string))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use tower::ServiceExt;

    fn set_cookie_value(resp: &axum::response::Response) -> String {
        resp.headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string()
    }

    fn cookie_header_from(set_cookie: &str) -> String {
        // "wayhouse_ui_session=<id>; HttpOnly; ..." -> "wayhouse_ui_session=<id>"
        set_cookie.split(';').next().unwrap().to_string()
    }

    #[tokio::test]
    async fn login_with_no_password_configured_always_succeeds() {
        let app = router(AppState::new(None));
        let resp = app
            .oneshot(
                HttpRequest::post("/ui/login")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"password":"anything"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(resp.headers().contains_key(header::SET_COOKIE));
    }

    #[tokio::test]
    async fn wrong_password_is_rejected() {
        let app = router(AppState::new(wayhouse_http::rotating::fixed("secret")));
        let resp = app
            .oneshot(
                HttpRequest::post("/ui/login")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"password":"wrong"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn the_release_status_needs_a_session_and_reports_the_running_version() {
        let app = router(AppState::new(wayhouse_http::rotating::fixed("secret")));
        let resp = app
            .clone()
            .oneshot(
                HttpRequest::get("/api/release")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        let resp = app
            .clone()
            .oneshot(
                HttpRequest::post("/ui/login")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"password":"secret"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        let cookie = cookie_header_from(&set_cookie_value(&resp));
        let resp = app
            .oneshot(
                HttpRequest::get("/api/release")
                    .header("cookie", cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 1 << 16)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["current"], env!("CARGO_PKG_VERSION"));
        assert_eq!(v["enabled"], false, "no watch is configured in tests");
        assert!(v["latest"].is_null());
    }

    #[tokio::test]
    async fn the_right_password_grants_a_session_that_unlocks_gated_routes() {
        let app = router(AppState::new(wayhouse_http::rotating::fixed("secret")));

        // Gated route rejects with no cookie at all.
        let resp = app
            .clone()
            .oneshot(HttpRequest::get("/ui/session").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        let resp = app
            .clone()
            .oneshot(
                HttpRequest::post("/ui/login")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"password":"secret"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let cookie = cookie_header_from(&set_cookie_value(&resp));

        let resp = app
            .oneshot(
                HttpRequest::get("/ui/session")
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 1 << 16)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["role"], "admin", "a --ui-password session is an admin");
    }

    #[tokio::test]
    async fn the_session_reports_admin_when_no_auth_is_configured() {
        let app = router(AppState::new(None));
        let resp = app
            .oneshot(HttpRequest::get("/ui/session").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let body = axum::body::to_bytes(resp.into_body(), 1 << 16)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["role"], "admin");
    }

    #[tokio::test]
    async fn logout_revokes_the_session_so_it_no_longer_unlocks_gated_routes() {
        let app = router(AppState::new(wayhouse_http::rotating::fixed("secret")));

        let resp = app
            .clone()
            .oneshot(
                HttpRequest::post("/ui/login")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"password":"secret"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        let cookie = cookie_header_from(&set_cookie_value(&resp));

        app.clone()
            .oneshot(
                HttpRequest::post("/ui/logout")
                    .header(header::COOKIE, cookie.clone())
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        let resp = app
            .oneshot(
                HttpRequest::get("/ui/session")
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    async fn login_and_logout_cookies(state: AppState) -> (String, String) {
        let app = router(state);
        let login = app
            .clone()
            .oneshot(
                HttpRequest::post("/ui/login")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"password":"secret"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(login.status(), StatusCode::OK);
        let logout = app
            .oneshot(HttpRequest::post("/ui/logout").body(Body::empty()).unwrap())
            .await
            .unwrap();
        (set_cookie_value(&login), set_cookie_value(&logout))
    }

    fn has_attr(set_cookie: &str, attr: &str) -> bool {
        set_cookie.split(';').any(|part| part.trim() == attr)
    }

    /// Served over HTTPS (`--tls-cert`): the browser must never send the session
    /// cookie over plain HTTP, so both the cookie and its expiry carry `Secure`.
    #[tokio::test]
    async fn a_tls_ui_marks_the_session_cookie_secure() {
        let state =
            AppState::new(wayhouse_http::rotating::fixed("secret")).with_secure_cookie(true);
        let (login, logout) = login_and_logout_cookies(state).await;
        assert!(has_attr(&login, "Secure"), "{login}");
        assert!(has_attr(&login, "HttpOnly"), "{login}");
        assert!(has_attr(&logout, "Secure"), "{logout}");
    }

    /// Plain HTTP: a `Secure` cookie would be dropped by the browser and login
    /// would loop, so it stays unmarked.
    #[tokio::test]
    async fn a_plain_http_ui_does_not_mark_the_cookie_secure() {
        let (login, logout) =
            login_and_logout_cookies(AppState::new(wayhouse_http::rotating::fixed("secret"))).await;
        assert!(!has_attr(&login, "Secure"), "{login}");
        assert!(!has_attr(&logout, "Secure"), "{logout}");
    }

    /// HTTP/2 lets a browser send each cookie in its own `cookie` header
    /// (RFC 9113 §8.2.3; Firefox does), and hyper does not join them — the
    /// session cookie behind another site's cookie on the same host must count.
    #[tokio::test]
    async fn the_session_cookie_is_found_in_any_cookie_header() {
        let app = router(AppState::new(wayhouse_http::rotating::fixed("secret")));
        let resp = app
            .clone()
            .oneshot(
                HttpRequest::post("/ui/login")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"password":"secret"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        let cookie = cookie_header_from(&set_cookie_value(&resp));

        let resp = app
            .oneshot(
                HttpRequest::get("/ui/session")
                    .header(header::COOKIE, "other_app=1")
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn a_garbage_cookie_is_rejected_not_a_panic() {
        let app = router(AppState::new(wayhouse_http::rotating::fixed("secret")));
        let resp = app
            .oneshot(
                HttpRequest::get("/ui/session")
                    .header(header::COOKIE, "wayhouse_ui_session=not-a-real-session")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    /// A per-process random password for a test user, so no password literal
    /// reaches the hasher (CodeQL's hard-coded cryptographic value, #68). It is
    /// looked up by name, never built from it, so the name literal does not flow
    /// into the password either.
    fn pw(user: &str) -> String {
        use std::collections::HashMap;
        use std::sync::{LazyLock, Mutex};
        static PASSWORDS: LazyLock<Mutex<HashMap<String, String>>> =
            LazyLock::new(|| Mutex::new(HashMap::new()));
        PASSWORDS
            .lock()
            .unwrap()
            .entry(user.to_owned())
            .or_insert_with(|| format!("{:032x}", rand::random::<u128>()))
            .clone()
    }

    fn login_body(user: &str) -> String {
        serde_json::json!({ "username": user, "password": pw(user) }).to_string()
    }

    fn users_state() -> AppState {
        let mut users = HashMap::new();
        users.insert(
            "alice".to_string(),
            UserRecord {
                username: "alice".into(),
                password_hash: crate::users::hash_password(&pw("alice")),
                role: Role::Admin,
            },
        );
        users.insert(
            "bob".to_string(),
            UserRecord {
                username: "bob".into(),
                password_hash: crate::users::hash_password(&pw("bob")),
                role: Role::Operator,
            },
        );
        AppState::new(None).with_users(users)
    }

    async fn login_as(app: &Router, username: &str, password: &str) -> Response {
        app.clone()
            .oneshot(
                HttpRequest::post("/ui/login")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({ "username": username, "password": password })
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_users_file_login_with_the_right_password_succeeds() {
        let app = router(users_state());
        let resp = login_as(&app, "alice", &pw("alice")).await;
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn a_users_file_login_with_the_wrong_password_is_rejected() {
        let app = router(users_state());
        let resp = login_as(&app, "alice", "wrong").await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_users_file_login_with_an_unknown_username_is_rejected() {
        let app = router(users_state());
        let resp = login_as(&app, "nobody", "anything").await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn an_operator_session_carries_the_operator_role() {
        let app = router(users_state());
        let resp = login_as(&app, "bob", &pw("bob")).await;
        let cookie = cookie_header_from(&set_cookie_value(&resp));

        let resp = app
            .oneshot(
                HttpRequest::get("/ui/session")
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["username"], "bob");
    }

    #[tokio::test]
    async fn an_operator_cannot_reach_an_admin_only_route() {
        let app = router(users_state());
        let resp = login_as(&app, "bob", &pw("bob")).await; // bob is Operator
        let cookie = cookie_header_from(&set_cookie_value(&resp));

        // No --controller-url configured, but the role gate must reject
        // this before the request ever gets that far — a 503 here would
        // mean the gate was skipped, not just that there's no controller.
        let resp = app
            .oneshot(
                HttpRequest::post("/api/config")
                    .header(header::COOKIE, cookie)
                    .body(Body::from("pools: []"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn an_admin_can_end_every_session_of_one_person() {
        let app = router(users_state());
        let mut cookies = Vec::new();
        for who in ["alice", "bob", "bob"] {
            let resp = login_as(&app, who, &pw(who)).await;
            cookies.push(cookie_header_from(&set_cookie_value(&resp)));
        }
        let resp = app
            .clone()
            .oneshot(
                HttpRequest::delete("/ui/sessions?username=bob")
                    .header(header::COOKIE, cookies[0].clone())
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], br#"{"ended":2}"#);
        let want = [
            StatusCode::OK,
            StatusCode::UNAUTHORIZED,
            StatusCode::UNAUTHORIZED,
        ];
        for (cookie, want) in cookies.into_iter().zip(want) {
            let resp = app
                .clone()
                .oneshot(
                    HttpRequest::get("/ui/session")
                        .header(header::COOKIE, cookie)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), want);
        }
    }

    #[tokio::test]
    async fn validate_is_admin_only_and_schema_is_for_viewers() {
        let app = router(users_state());
        let resp = login_as(&app, "bob", &pw("bob")).await; // bob is Operator
        let cookie = cookie_header_from(&set_cookie_value(&resp));
        let resp = app
            .clone()
            .oneshot(
                HttpRequest::post("/api/config/validate")
                    .header(header::COOKIE, cookie.clone())
                    .body(Body::from("pools: []"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        // 503 (no controller configured), not 403: the gate let the read through.
        let resp = app
            .oneshot(
                HttpRequest::get("/api/config/schema")
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn process_flags_are_readable_by_a_viewer_and_changeable_only_by_an_admin() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(users_state().with_settings_dir(dir.path().to_path_buf()));
        let resp = login_as(&app, "bob", &pw("bob")).await; // bob is Operator
        let cookie = cookie_header_from(&set_cookie_value(&resp));
        let call = |method: &str, path: &str| {
            let req = HttpRequest::builder()
                .method(method)
                .uri(path)
                .header(header::COOKIE, cookie.clone())
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"values":{},"rev":0}"#))
                .unwrap();
            let app = app.clone();
            async move { app.oneshot(req).await.unwrap().status() }
        };
        assert_eq!(call("GET", "/api/process").await, StatusCode::OK);
        for (m, p) in [
            ("PUT", "/api/process/controller"),
            ("POST", "/api/process/controller/confirm"),
            ("POST", "/api/process/controller/undo"),
        ] {
            assert_eq!(call(m, p).await, StatusCode::FORBIDDEN, "{m} {p}");
        }
    }

    #[tokio::test]
    async fn an_operator_cannot_change_a_plugin_install_or_the_acme_setup() {
        let app = router(users_state());
        let resp = login_as(&app, "bob", &pw("bob")).await; // bob is Operator
        let cookie = cookie_header_from(&set_cookie_value(&resp));
        for (method, path) in [
            ("POST", "/api/plugins"),
            ("POST", "/api/plugins/modules"),
            ("POST", "/api/plugins/abc/enable"),
            ("DELETE", "/api/plugins/abc"),
            ("PUT", "/api/plugins/abc/config"),
            ("GET", "/api/plugins/file/plan"),
            ("GET", "/api/plugins/abc/secrets"),
            ("PUT", "/api/plugins/abc/secrets/TOKEN"),
            ("DELETE", "/api/plugins/abc/secrets/TOKEN"),
            ("POST", "/api/plugins/abc/webhook"),
            ("DELETE", "/api/plugins/abc/webhook"),
            ("PUT", "/api/features/overrides/acl"),
            ("DELETE", "/api/features/overrides/acl"),
            ("GET", "/api/secrets"),
            ("PUT", "/api/secrets/gossip-psk"),
            ("DELETE", "/api/secrets/gossip-psk"),
            ("PUT", "/api/acme/sites/panel"),
            ("DELETE", "/api/acme/sites/panel"),
            ("POST", "/api/acme/gateways"),
            ("DELETE", "/api/acme/gateways/edge-1"),
            ("POST", "/api/enrollments"),
            ("GET", "/api/enrollments"),
            ("DELETE", "/api/enrollments/abc123"),
            ("POST", "/api/tunnel/origins/fra-1/psk/rotate"),
            ("DELETE", "/api/tunnel/origins/fra-1"),
            ("DELETE", "/api/tunnel/proxies/edge-1"),
            ("DELETE", "/ui/sessions?username=alice"),
        ] {
            let resp = app
                .clone()
                .oneshot(
                    HttpRequest::builder()
                        .method(method)
                        .uri(path)
                        .header(header::COOKIE, cookie.clone())
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{method} {path}");
        }
    }

    #[tokio::test]
    async fn a_viewer_cannot_reach_an_operator_route_but_can_reach_a_viewer_one() {
        let mut users = HashMap::new();
        users.insert(
            "carol".to_string(),
            UserRecord {
                username: "carol".into(),
                password_hash: crate::users::hash_password(&pw("carol")),
                role: Role::Viewer,
            },
        );
        let app = router(AppState::new(None).with_users(users));
        let resp = login_as(&app, "carol", &pw("carol")).await;
        let cookie = cookie_header_from(&set_cookie_value(&resp));

        let resp = app
            .clone()
            .oneshot(
                HttpRequest::post("/api/fleet/instances/proxy-1/drain")
                    .header(header::COOKIE, cookie.clone())
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // A viewer-level route: 503 (no aggregator configured), never 401/403 —
        // proves the gate let a Viewer through to the handler itself.
        let resp = app
            .oneshot(
                HttpRequest::get("/api/fleet/pools")
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    async fn post_login(app: &Router, body: &str) -> Response {
        app.clone()
            .oneshot(
                HttpRequest::post("/ui/login")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_owned()))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn the_session_cookie_carries_the_absolute_max_age() {
        let app = router(AppState::new(None).with_session_limits(SessionLimits {
            max_age: std::time::Duration::from_secs(1234),
            ..SessionLimits::default()
        }));
        let resp = post_login(&app, r#"{"password":"x"}"#).await;
        assert!(set_cookie_value(&resp).contains("Max-Age=1234"));
    }

    #[tokio::test]
    async fn an_expired_session_is_rejected_like_no_session() {
        let app = router(
            AppState::new(wayhouse_http::rotating::fixed("secret")).with_session_limits(
                SessionLimits {
                    idle_timeout: std::time::Duration::from_millis(50),
                    ..SessionLimits::default()
                },
            ),
        );
        let resp = post_login(&app, r#"{"password":"secret"}"#).await;
        let cookie = cookie_header_from(&set_cookie_value(&resp));
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        let resp = app
            .oneshot(
                HttpRequest::get("/ui/session")
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    /// `delay_users`: a username is refused for an hour after each attempt
    /// (otherwise never delayed), so one attempt shows the limit.
    fn tight_login_limits(per_ip: u32, delay_users: bool) -> LoginLimits {
        use crate::login_limit::{Backoff, Bucket};
        let slow = std::time::Duration::from_secs(3600);
        let user_delay = if delay_users {
            slow
        } else {
            std::time::Duration::ZERO
        };
        LoginLimits {
            per_ip: Bucket {
                burst: per_ip,
                refill: slow,
            },
            per_username: Backoff {
                base: user_delay,
                cap: user_delay,
                forget: slow,
            },
            per_username_total: Bucket {
                burst: 1_000_000,
                refill: std::time::Duration::from_secs(1),
            },
            max_keys: 100,
        }
    }

    #[tokio::test]
    async fn login_attempts_beyond_the_per_ip_burst_get_429_with_retry_after() {
        let app = router(
            AppState::new(wayhouse_http::rotating::fixed("secret"))
                .with_login_limits(tight_login_limits(2, false)),
        );
        for _ in 0..2 {
            let resp = post_login(&app, r#"{"password":"wrong"}"#).await;
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        }
        let resp = post_login(&app, r#"{"password":"secret"}"#).await;
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(resp.headers().contains_key(header::RETRY_AFTER));
        assert!(!resp.headers().contains_key(header::SET_COOKIE));
    }

    #[tokio::test]
    async fn a_second_login_attempt_for_a_username_gets_429_until_its_delay_passes() {
        let app = router(users_state().with_login_limits(tight_login_limits(100, true)));
        let resp = post_login(&app, r#"{"username":"alice","password":"nope"}"#).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let resp = post_login(&app, &login_body("alice")).await;
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        // Another username is unaffected.
        let resp = post_login(&app, &login_body("bob")).await;
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn unknown_names_are_throttled_exactly_like_real_accounts() {
        // A username delay: the second attempt is refused whether or
        // not the name is an account, so the throttle is no existence oracle.
        for (name, body) in [
            ("alice", r#"{"username":"alice","password":"x"}"#),
            ("nobody", r#"{"username":"nobody","password":"x"}"#),
        ] {
            let app = router(users_state().with_login_limits(tight_login_limits(100, true)));
            let first = post_login(&app, body).await.status();
            let second = post_login(&app, body).await.status();
            assert_eq!(first, StatusCode::UNAUTHORIZED, "{name}");
            assert_eq!(second, StatusCode::TOO_MANY_REQUESTS, "{name}");
        }
    }

    #[tokio::test]
    async fn a_successful_login_clears_the_username_delay() {
        let app = router(users_state().with_login_limits(tight_login_limits(100, true)));
        for _ in 0..3 {
            let resp = post_login(&app, &login_body("alice")).await;
            assert_eq!(resp.status(), StatusCode::OK);
        }
        // A failure starts the delay again.
        let resp = post_login(&app, r#"{"username":"alice","password":"nope"}"#).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let resp = post_login(&app, &login_body("alice")).await;
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn over_a_real_socket_the_limit_keys_on_the_peer_address() {
        let app = router(
            AppState::new(wayhouse_http::rotating::fixed("secret"))
                .with_login_limits(tight_login_limits(1, false)),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<wayhouse_http::tls::PeerAddr>(),
            )
            .await
        });
        let client = reqwest::Client::new();
        let url = format!("http://{addr}/ui/login");
        let post = || {
            client
                .post(&url)
                .json(&serde_json::json!({"password": "wrong"}))
        };
        assert_eq!(post().send().await.unwrap().status(), 401);
        assert_eq!(post().send().await.unwrap().status(), 429);
    }

    #[tokio::test]
    async fn an_oversized_username_is_rejected_without_touching_the_limiter() {
        let app = router(users_state().with_login_limits(tight_login_limits(1, true)));
        let body = format!(r#"{{"username":"{}","password":"x"}}"#, "a".repeat(5000));
        let body: &'static str = Box::leak(body.into_boxed_str());
        // Twice: a 401 both times (not 429) shows no limiter token was spent.
        for _ in 0..2 {
            let resp = post_login(&app, body).await;
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        }
    }
}
