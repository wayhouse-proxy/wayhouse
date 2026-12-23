//! Scoped tokens for the components that talk to the controller but must not administer it.
//!
//! `--auth-token` is the admin token and works everywhere. `--proxy-token`, `--agent-token` and
//! (optionally) `--ui-token` each unlock a fixed list of method and path pairs (what that component really calls) and
//! nothing else, so a compromised edge proxy cannot submit config, install plugins or write
//! secrets (#589). [`promote`] runs once, outside every router: a scoped token on an allowed
//! request is exchanged for the admin token, so the per-module bearer layers stay untouched.

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{header, HeaderValue, Method};
use axum::middleware::Next;
use axum::response::Response;
use wayhouse_http::rotating::RotatingSecret;

/// What a scoped token may call. `*` stands for exactly one path segment.
type Allowed = &'static [(&'static Method, &'static str)];

const PROXY: Allowed = &[
    (&Method::GET, "/config"),
    (&Method::GET, "/config/subscribe"),
    (&Method::GET, "/secrets/*/sealed"),
    (&Method::GET, "/plugin-routes/subscribe"),
    (&Method::GET, "/intent/subscribe"),
    (&Method::GET, "/peers/subscribe"),
    (&Method::GET, "/peers/*"),
    (&Method::GET, "/features/overrides"),
    (&Method::POST, "/proxy-peers"),
    (&Method::POST, "/backend-health"),
];

const AGENT: Allowed = &[
    (&Method::POST, "/peers"),
    (&Method::GET, "/proxy-peers/subscribe"),
];

/// What the operator console (`wayhouse-ui`) calls on the controller: the config, plugin, ACME,
/// feature, secret-name, enrollment and tunnel-release routes it proxies, and its `/ui/*` records.
/// Not on the list: sealed secret reads (`/secrets/*/sealed`), tunnel keys (`/peers/*/psk`),
/// registrations (`/peers`, `/proxy-peers` beyond a release), every machine stream
/// (`*/subscribe`), `/intent/*`, `/ha/*` and the adopt route. A test walks the UI's own routes so
/// a new proxied path cannot be left off this list unnoticed.
const UI: Allowed = &[
    (&Method::GET, "/config"),
    (&Method::POST, "/config"),
    (&Method::GET, "/config/schema"),
    (&Method::POST, "/config/validate"),
    (&Method::GET, "/config/revisions"),
    (&Method::GET, "/config/revisions/*"),
    (&Method::GET, "/config/revisions/*/diff"),
    (&Method::GET, "/config/pending"),
    (&Method::POST, "/config/rollback/*"),
    (&Method::POST, "/config/promote/*"),
    (&Method::POST, "/config/confirm/*"),
    (&Method::POST, "/config/revert"),
    (&Method::GET, "/tunnel/addresses"),
    (&Method::DELETE, "/peers/*"),
    (&Method::POST, "/peers/*/psk/rotate"),
    (&Method::DELETE, "/proxy-peers/*"),
    (&Method::GET, "/plugins"),
    (&Method::POST, "/plugins"),
    (&Method::GET, "/plugin-routes"),
    (&Method::POST, "/plugins/modules"),
    (&Method::GET, "/plugins/file/plan"),
    (&Method::GET, "/plugins/*"),
    (&Method::DELETE, "/plugins/*"),
    (&Method::GET, "/plugins/*/status"),
    (&Method::POST, "/plugins/*/enable"),
    (&Method::POST, "/plugins/*/disable"),
    (&Method::PUT, "/plugins/*/config"),
    (&Method::GET, "/plugins/*/secrets"),
    (&Method::PUT, "/plugins/*/secrets/*"),
    (&Method::DELETE, "/plugins/*/secrets/*"),
    (&Method::POST, "/plugins/*/webhook"),
    (&Method::DELETE, "/plugins/*/webhook"),
    (&Method::GET, "/admin/plugins/secrets/keys"),
    (&Method::POST, "/admin/plugins/secrets/rewrap"),
    (&Method::POST, "/admin/acme/rewrap"),
    (&Method::POST, "/secrets/rewrap"),
    (&Method::GET, "/acme/sites"),
    (&Method::PUT, "/acme/sites/*"),
    (&Method::DELETE, "/acme/sites/*"),
    (&Method::GET, "/acme/gateways"),
    (&Method::POST, "/acme/gateways"),
    (&Method::DELETE, "/acme/gateways/*"),
    (&Method::GET, "/acme/account"),
    (&Method::GET, "/features"),
    (&Method::GET, "/features/overrides"),
    (&Method::PUT, "/features/overrides/*"),
    (&Method::DELETE, "/features/overrides/*"),
    (&Method::GET, "/secrets"),
    (&Method::PUT, "/secrets/*"),
    (&Method::DELETE, "/secrets/*"),
    (&Method::GET, "/enrollments"),
    (&Method::GET, "/enrollments/step-up"),
    (&Method::POST, "/enrollments"),
    (&Method::DELETE, "/enrollments/*"),
    (&Method::GET, "/ui/*"),
    (&Method::PUT, "/ui/*"),
    (&Method::GET, "/ui/*/*"),
    (&Method::PUT, "/ui/*/*"),
    (&Method::DELETE, "/ui/*/*"),
    (&Method::POST, "/ui/dashboards/*/rename"),
    (&Method::POST, "/ui/sessions/*/touch"),
    (&Method::DELETE, "/ui/sessions"),
];

/// What an enrolled origin's own token may call: the agent's list plus its tunnel key, which
/// the handler then holds to the token's own name.
const ORIGIN: Allowed = &[
    (&Method::POST, "/peers"),
    (&Method::GET, "/proxy-peers/subscribe"),
    (&Method::GET, "/peers/*/psk"),
];

/// Who a promoted request came from, put on the request for the handlers that must tell the
/// callers apart. A request with no `Caller` came in with the admin token itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Caller {
    /// The shared `--proxy-token`.
    Proxy,
    /// The shared `--agent-token`: any origin's agent, so it may not touch an origin that holds
    /// its own token.
    SharedAgent,
    /// The token enrollment issued to one origin; the name it may act for.
    Origin(String),
    /// The `--ui-token`: the operator console.
    Ui,
}

/// Finds the origin a token (not the shared ones) was issued to. Reads the replicated store,
/// so a follower sees a new or revoked token once its apply catches up.
pub type OriginLookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Startup rule: with an admin token, the proxy and agent tokens are required, each at least 16
/// bytes and all different, so no component quietly keeps using the admin token. `--ui-token` is
/// optional (without it a `ui` enrollment hands out the admin token); when given it must meet the
/// same rules and needs `--auth-token`.
pub fn check(
    admin: Option<&str>,
    proxy: Option<&str>,
    agent: Option<&str>,
    ui: Option<&str>,
) -> Result<(), String> {
    wayhouse_http::policy::check_optional_secret("--proxy-token", proxy)?;
    wayhouse_http::policy::check_optional_secret("--agent-token", agent)?;
    wayhouse_http::policy::check_optional_secret("--ui-token", ui)?;
    let Some(admin) = admin else {
        return match (proxy, agent, ui) {
            (None, None, None) => Ok(()),
            _ => Err("--proxy-token, --agent-token and --ui-token need --auth-token".into()),
        };
    };
    let (Some(proxy), Some(agent)) = (proxy, agent) else {
        return Err(
            "--auth-token needs --proxy-token and --agent-token too, so proxies and \
                    agents do not hold the admin token (#589)"
                .into(),
        );
    };
    let mut all = vec![admin, proxy, agent];
    all.extend(ui);
    if (1..all.len()).any(|i| all[..i].contains(&all[i])) {
        return Err(
            "--auth-token, --proxy-token, --agent-token and --ui-token must all differ".into(),
        );
    }
    Ok(())
}

#[derive(Clone)]
pub struct ScopedTokens {
    admin: Arc<RotatingSecret>,
    scoped: Vec<(Arc<RotatingSecret>, Allowed, Caller)>,
    origins: Option<OriginLookup>,
}

impl ScopedTokens {
    /// `None` when there is nothing to promote (no admin token, or no scoped token set).
    pub fn new(
        admin: crate::Token,
        proxy: crate::Token,
        agent: crate::Token,
        ui: crate::Token,
    ) -> Option<Self> {
        let admin = admin?;
        let scoped: Vec<_> = [
            (proxy, PROXY, Caller::Proxy),
            (agent, AGENT, Caller::SharedAgent),
            (ui, UI, Caller::Ui),
        ]
        .into_iter()
        .filter_map(|(t, a, c)| Some((t?, a, c)))
        .collect();
        (!scoped.is_empty()).then_some(Self {
            admin,
            scoped,
            origins: None,
        })
    }

    /// Also accept the tokens enrollment issued to single origins.
    #[must_use]
    pub fn with_origin_tokens(mut self, lookup: OriginLookup) -> Self {
        self.origins = Some(lookup);
        self
    }
}

fn allows(allowed: Allowed, method: &Method, path: &str) -> bool {
    allowed.iter().any(|(m, pattern)| {
        *m == method && {
            let mut got = path.split('/');
            let mut want = pattern.split('/');
            loop {
                match (got.next(), want.next()) {
                    (None, None) => break true,
                    (Some(g), Some("*")) => {
                        if g.is_empty() {
                            break false;
                        }
                    }
                    (Some(g), Some(w)) if g == w => {}
                    _ => break false,
                }
            }
        }
    })
}

/// The scoped tokens (besides the admin token, which works everywhere) that may call `method` on
/// `path`, as `(name, what it is)`. Where a route's OpenAPI description gets its "Tokens" line, so
/// the docs cannot disagree with the tables above.
pub fn accepted_by(method: &Method, path: &str) -> Vec<&'static str> {
    [
        ("proxy", PROXY),
        ("agent", AGENT),
        ("ui", UI),
        ("origin", ORIGIN),
    ]
    .into_iter()
    .filter(|(_, allowed)| allows(allowed, method, path))
    .map(|(name, _)| name)
    .collect()
}

pub async fn promote(State(t): State<ScopedTokens>, mut req: Request, next: Next) -> Response {
    let presented = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    let scope = presented.and_then(|p| t.scoped.iter().find(|(tok, _, _)| tok.accepts(p)));
    let caller = match (scope, presented, &t.origins) {
        (Some((_, allowed, caller)), _, _) => {
            allows(allowed, req.method(), req.uri().path()).then(|| caller.clone())
        }
        // Not a shared token: an origin's own, looked up only for a call it could make, so a
        // stray bearer on any other route costs no store read.
        (None, Some(p), Some(lookup)) if allows(ORIGIN, req.method(), req.uri().path()) => {
            lookup(p).map(Caller::Origin)
        }
        _ => None,
    };
    // The value the inner layers accept and, on a follower, forward to the leader.
    let admin = HeaderValue::from_str(&format!("Bearer {}", t.admin.signing())).ok();
    if let (Some(caller), Some(admin)) = (caller, admin) {
        req.headers_mut().insert(header::AUTHORIZATION, admin);
        req.extensions_mut().insert(caller);
    }
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixed_token;
    use axum::body::Body;
    use axum::http::StatusCode;
    use axum::middleware;
    use axum::routing::any;
    use axum::Router;
    use tower::ServiceExt;

    const ADMIN: &str = "admin-token-0123456789";
    const PROXY_T: &str = "proxy-token-0123456789";
    const AGENT_T: &str = "agent-token-0123456789";
    const UI_T: &str = "ui-token-0123456789-x";

    /// A stand-in for the real routers: everything sits behind the admin bearer check, and the
    /// scoped-token layer wraps the whole thing exactly as `main.rs` does.
    fn app() -> Router {
        let tokens = ScopedTokens::new(
            fixed_token(ADMIN),
            fixed_token(PROXY_T),
            fixed_token(AGENT_T),
            fixed_token(UI_T),
        )
        .unwrap();
        Router::new()
            .route("/{*any}", any(|| async { "ok" }))
            .route_layer(middleware::from_fn_with_state(
                wayhouse_http::server::BearerAuth::maybe_rotating(fixed_token(ADMIN)),
                wayhouse_http::server::require_bearer,
            ))
            .layer(middleware::from_fn_with_state(tokens, promote))
    }

    async fn status(method: &str, path: &str, token: &str) -> StatusCode {
        app()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn the_proxy_token_reaches_what_a_proxy_calls() {
        for (m, p) in [
            ("GET", "/config"),
            ("GET", "/config/subscribe"),
            ("GET", "/secrets/gossip-psk/sealed"),
            ("GET", "/plugin-routes/subscribe"),
            ("GET", "/intent/subscribe"),
            ("GET", "/peers/subscribe"),
            ("GET", "/peers/home"),
            ("GET", "/features/overrides"),
            ("POST", "/proxy-peers"),
            ("POST", "/backend-health"),
        ] {
            assert_eq!(status(m, p, PROXY_T).await, StatusCode::OK, "{m} {p}");
        }
    }

    #[tokio::test]
    async fn the_ui_token_reaches_what_the_console_proxies() {
        for (m, p) in [
            ("GET", "/config"),
            ("POST", "/config"),
            ("POST", "/config/validate"),
            ("GET", "/config/revisions/3/diff"),
            ("POST", "/config/rollback/3"),
            ("GET", "/tunnel/addresses"),
            ("POST", "/peers/home/psk/rotate"),
            ("DELETE", "/peers/home"),
            ("DELETE", "/proxy-peers/edge"),
            ("GET", "/plugins/file/plan"),
            ("PUT", "/plugins/abc/secrets/token"),
            ("POST", "/plugins/abc/webhook"),
            ("PUT", "/acme/sites/panel"),
            ("PUT", "/features/overrides/acl"),
            ("GET", "/secrets"),
            ("PUT", "/secrets/gossip-psk"),
            ("POST", "/enrollments"),
            ("DELETE", "/enrollments/abc123"),
            ("GET", "/ui/dashboards"),
            ("PUT", "/ui/dashboards/ops"),
            ("DELETE", "/ui/dashboards/ops"),
            ("GET", "/admin/plugins/secrets/keys"),
            ("POST", "/admin/plugins/secrets/rewrap"),
            ("POST", "/admin/acme/rewrap"),
            ("POST", "/secrets/rewrap"),
            ("POST", "/ui/dashboards/ops/rename"),
            ("PUT", "/ui/sessions/abc"),
            ("GET", "/ui/sessions/abc"),
            ("DELETE", "/ui/sessions/abc"),
            ("DELETE", "/ui/sessions"),
            ("POST", "/ui/sessions/abc/touch"),
        ] {
            assert_eq!(status(m, p, UI_T).await, StatusCode::OK, "{m} {p}");
        }
    }

    #[tokio::test]
    async fn the_ui_token_cannot_read_secrets_keys_or_machine_streams() {
        for (m, p) in [
            ("GET", "/secrets/gossip-psk/sealed"),
            ("GET", "/secrets/a/b/sealed"),
            ("GET", "/peers/home/psk"),
            ("GET", "/peers/home"),
            ("GET", "/peers"),
            ("GET", "/proxy-peers/edge"),
            ("POST", "/peers"),
            ("POST", "/proxy-peers"),
            ("POST", "/backend-health"),
            ("GET", "/config/subscribe"),
            ("GET", "/peers/subscribe"),
            ("GET", "/proxy-peers/subscribe"),
            ("GET", "/plugin-routes/subscribe"),
            ("GET", "/intent/subscribe"),
            ("GET", "/intent/anything"),
            ("POST", "/admin/adopt"),
            ("GET", "/ha/members"),
            ("POST", "/ha/join"),
        ] {
            assert_eq!(
                status(m, p, UI_T).await,
                StatusCode::UNAUTHORIZED,
                "{m} {p}"
            );
        }
    }

    #[test]
    fn the_ui_token_is_optional_but_held_to_the_same_rules() {
        let (a, p, g) = (ADMIN, PROXY_T, AGENT_T);
        assert!(check(Some(a), Some(p), Some(g), Some(UI_T)).is_ok());
        assert!(check(Some(a), Some(p), Some(g), Some(a)).is_err());
        assert!(check(Some(a), Some(p), Some(g), Some(p)).is_err());
        assert!(check(Some(a), Some(p), Some(g), Some(g)).is_err());
        assert!(check(Some(a), Some(p), Some(g), Some("short")).is_err());
        assert!(check(None, None, None, Some(UI_T)).is_err());
    }

    #[tokio::test]
    async fn the_proxy_token_cannot_administer() {
        for (m, p) in [
            ("POST", "/config"),
            ("POST", "/config/rollback/3"),
            ("GET", "/config/revisions"),
            ("GET", "/secrets"),
            ("PUT", "/secrets/x"),
            ("PUT", "/features/overrides/x"),
            ("DELETE", "/features/overrides/x"),
            ("GET", "/secrets/x"),
            ("GET", "/secrets//sealed"),
            ("GET", "/secrets/a/b/sealed"),
            ("POST", "/plugins"),
            ("GET", "/plugins"),
            ("GET", "/acme/bundles"),
            ("POST", "/admin/adopt"),
            ("POST", "/peers"),
            ("DELETE", "/peers/home"),
            ("GET", "/peers/a/b"),
            ("GET", "/peers"),
            ("GET", "/proxy-peers/subscribe"),
            ("GET", "/config/"),
        ] {
            assert_eq!(
                status(m, p, PROXY_T).await,
                StatusCode::UNAUTHORIZED,
                "{m} {p}"
            );
        }
    }

    #[tokio::test]
    async fn the_agent_token_is_its_own_scope() {
        assert_eq!(status("POST", "/peers", AGENT_T).await, StatusCode::OK);
        assert_eq!(
            status("GET", "/proxy-peers/subscribe", AGENT_T).await,
            StatusCode::OK
        );
        for (m, p) in [
            ("GET", "/config"),
            ("POST", "/proxy-peers"),
            ("GET", "/secrets/x/sealed"),
        ] {
            assert_eq!(
                status(m, p, AGENT_T).await,
                StatusCode::UNAUTHORIZED,
                "{m} {p}"
            );
        }
    }

    const ORIGIN_T: &str = "origin-token-for-home-0123456789";

    /// The same stand-in, with one enrolled origin ("home") and a handler that echoes who the
    /// layer says is calling.
    async fn origin_call(method: &str, path: &str, token: &str) -> (StatusCode, String) {
        let tokens = ScopedTokens::new(
            fixed_token(ADMIN),
            fixed_token(PROXY_T),
            fixed_token(AGENT_T),
            fixed_token(UI_T),
        )
        .unwrap()
        .with_origin_tokens(Arc::new(|t| (t == ORIGIN_T).then(|| "home".to_string())));
        let app =
            Router::new()
                .route(
                    "/{*any}",
                    any(|c: Option<axum::Extension<Caller>>| async move {
                        format!("{:?}", c.map(|c| c.0))
                    }),
                )
                .route_layer(middleware::from_fn_with_state(
                    wayhouse_http::server::BearerAuth::maybe_rotating(fixed_token(ADMIN)),
                    wayhouse_http::server::require_bearer,
                ))
                .layer(middleware::from_fn_with_state(tokens, promote));
        let resp = app
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    #[tokio::test]
    async fn an_origins_own_token_reaches_the_agent_routes_and_its_tunnel_key_as_that_origin() {
        for (m, p) in [
            ("POST", "/peers"),
            ("GET", "/proxy-peers/subscribe"),
            ("GET", "/peers/home/psk"),
        ] {
            let (st, who) = origin_call(m, p, ORIGIN_T).await;
            assert_eq!(st, StatusCode::OK, "{m} {p}");
            assert_eq!(who, "Some(Origin(\"home\"))", "{m} {p}");
        }
        for (m, p) in [
            ("GET", "/config"),
            ("POST", "/proxy-peers"),
            ("GET", "/peers/home"),
            ("GET", "/peers/home/psk/x"),
            ("POST", "/peers/home/psk"),
            ("POST", "/peers/home/psk/rotate"),
            ("GET", "/secrets/x/sealed"),
            ("DELETE", "/peers/home"),
        ] {
            assert_eq!(
                origin_call(m, p, ORIGIN_T).await.0,
                StatusCode::UNAUTHORIZED,
                "{m} {p}"
            );
        }
    }

    #[tokio::test]
    async fn the_shared_tokens_are_named_and_the_shared_agent_token_has_no_tunnel_key_route() {
        assert_eq!(
            origin_call("POST", "/peers", AGENT_T).await.1,
            "Some(SharedAgent)"
        );
        assert_eq!(
            origin_call("POST", "/proxy-peers", PROXY_T).await.1,
            "Some(Proxy)"
        );
        assert_eq!(
            origin_call("GET", "/peers/home/psk", AGENT_T).await.0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            origin_call("GET", "/peers/home/psk", PROXY_T).await.0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            origin_call("GET", "/peers/home/psk", "not-a-token").await.0,
            StatusCode::UNAUTHORIZED
        );
        // The admin token comes in as itself: no caller to restrict.
        assert_eq!(
            origin_call("GET", "/peers/home/psk", ADMIN).await,
            (StatusCode::OK, "None".into())
        );
    }

    #[tokio::test]
    async fn the_admin_token_and_a_wrong_token_behave_as_before() {
        assert_eq!(status("POST", "/config", ADMIN).await, StatusCode::OK);
        assert_eq!(
            status("GET", "/config", "nope").await,
            StatusCode::UNAUTHORIZED
        );
    }

    #[test]
    fn startup_requires_both_scoped_tokens_with_an_admin_token() {
        let (a, p, g) = (ADMIN, PROXY_T, AGENT_T);
        assert!(check(None, None, None, None).is_ok());
        assert!(check(Some(a), Some(p), Some(g), None).is_ok());
        assert!(check(Some(a), None, Some(g), None).is_err());
        assert!(check(Some(a), Some(p), None, None).is_err());
        assert!(check(None, Some(p), None, None).is_err());
        assert!(check(Some(a), Some(a), Some(g), None).is_err());
        assert!(check(Some(a), Some(p), Some(p), None).is_err());
        assert!(check(Some(a), Some("short"), Some(g), None).is_err());
    }

    #[test]
    fn nothing_to_promote_without_both_an_admin_and_a_scoped_token() {
        assert!(ScopedTokens::new(None, fixed_token(PROXY_T), None, None).is_none());
        assert!(ScopedTokens::new(fixed_token(ADMIN), None, None, None).is_none());
    }
}
