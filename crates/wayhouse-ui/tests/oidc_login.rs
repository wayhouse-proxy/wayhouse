//! SSO login against a mock identity provider (#922): the happy path and the negative tests for
//! the threats in the design (state, nonce, issuer, audience, expiry, algorithm confusion, key
//! rotation, open redirect, role mapping, local login switched off).

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::rsa::{KeyPair as RsaKeyPair, KeySize};
use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair, RSA_PKCS1_SHA256};
use axum::body::Body;
use axum::extract::{Form, State};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::response::IntoResponse;
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use base64::Engine;
use serde_json::{json, Value};
use tower::ServiceExt;
use wayhouse_ui::api::{router, AppState};
use wayhouse_ui::oidc::{Oidc, OidcConfig};
use wayhouse_ui::role::Role;

const CLIENT_ID: &str = "wayhouse-ui";
const CLIENT_SECRET: &str = "the-shared-client-value";
const ACCESS_TOKEN: &str = "at-9f3c7e51-distinct-access-token";
const PUBLIC_URL: &str = "http://localhost:9903";

#[derive(Clone)]
enum Alg {
    Ed,
    Rs,
    /// HMAC with the client secret: the algorithm-confusion attempt.
    Hs256,
    None,
}

/// What the mock provider puts into the next ID token for a code.
#[derive(Clone)]
struct Spec {
    challenge: String,
    claims: Value,
    alg: Alg,
    kid: &'static str,
}

struct Idp {
    url: Mutex<String>,
    ed: Ed25519KeyPair,
    ed2: Ed25519KeyPair,
    rsa: RsaKeyPair,
    jwks: Mutex<Vec<Value>>,
    codes: Mutex<HashMap<String, Spec>>,
    discovery_hits: AtomicUsize,
    /// Endpoints the discovery document names instead of its own.
    jwks_uri: Mutex<Option<String>>,
    token_uri: Mutex<Option<String>>,
    big_jwks: std::sync::atomic::AtomicBool,
    token_calls: Mutex<Vec<(HeaderMap, HashMap<String, String>)>>,
    /// The UserInfo answer (status, content type, body); the endpoint is advertised only if set.
    userinfo: Mutex<Option<(u16, &'static str, String)>>,
    userinfo_uri: Mutex<Option<String>>,
    userinfo_calls: Mutex<Vec<HeaderMap>>,
    /// The `end_session_endpoint` the discovery document advertises, if any.
    end_session: Mutex<Option<String>>,
    /// The last ID token this provider issued.
    last_id_token: Mutex<String>,
    /// While set, the discovery document answers 500 (the provider is down).
    down: std::sync::atomic::AtomicBool,
}

fn jwk_ed(kid: &str, kp: &Ed25519KeyPair) -> Value {
    json!({"kty":"OKP","crv":"Ed25519","use":"sig","alg":"EdDSA","kid":kid,
           "x": B64.encode(kp.public_key().as_ref())})
}

impl Idp {
    fn sign(&self, spec: &Spec) -> String {
        let alg = match spec.alg {
            Alg::Ed => "EdDSA",
            Alg::Rs => "RS256",
            Alg::Hs256 => "HS256",
            Alg::None => "none",
        };
        let head = B64.encode(json!({"alg":alg,"typ":"JWT","kid":spec.kid}).to_string());
        let body = B64.encode(spec.claims.to_string());
        let msg = format!("{head}.{body}");
        let sig = match spec.alg {
            Alg::Ed => {
                let kp = if spec.kid == "k2" {
                    &self.ed2
                } else {
                    &self.ed
                };
                kp.sign(msg.as_bytes()).as_ref().to_vec()
            }
            Alg::Rs => {
                let mut sig = vec![0u8; self.rsa.public_modulus_len()];
                self.rsa
                    .sign(
                        &RSA_PKCS1_SHA256,
                        &SystemRandom::new(),
                        msg.as_bytes(),
                        &mut sig,
                    )
                    .unwrap();
                sig
            }
            Alg::Hs256 => {
                let key = aws_lc_rs::hmac::Key::new(
                    aws_lc_rs::hmac::HMAC_SHA256,
                    CLIENT_SECRET.as_bytes(),
                );
                aws_lc_rs::hmac::sign(&key, msg.as_bytes())
                    .as_ref()
                    .to_vec()
            }
            Alg::None => Vec::new(),
        };
        format!("{msg}.{}", B64.encode(sig))
    }
}

async fn discovery(State(idp): State<Arc<Idp>>) -> Response {
    idp.discovery_hits.fetch_add(1, Ordering::SeqCst);
    if idp.down.load(Ordering::SeqCst) {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let u = idp.url.lock().unwrap().clone();
    Json(json!({
        "issuer": u, "authorization_endpoint": format!("{u}/authorize"),
        "token_endpoint": idp.token_uri.lock().unwrap().clone().unwrap_or(format!("{u}/token")),
        "jwks_uri": idp.jwks_uri.lock().unwrap().clone().unwrap_or(format!("{u}/jwks")),
        "response_types_supported": ["code"], "subject_types_supported": ["public"],
        "id_token_signing_alg_values_supported": ["EdDSA", "RS256"],
        "end_session_endpoint": idp.end_session.lock().unwrap().clone(),
        "userinfo_endpoint": idp.userinfo.lock().unwrap().as_ref().map(|_| {
            idp.userinfo_uri.lock().unwrap().clone().unwrap_or(format!("{u}/userinfo"))
        }),
    }))
    .into_response()
}

/// A token endpoint that only redirects to the real one.
async fn token_moved(State(idp): State<Arc<Idp>>) -> Response {
    let u = idp.url.lock().unwrap().clone();
    Response::builder()
        .status(StatusCode::TEMPORARY_REDIRECT)
        .header(header::LOCATION, format!("{u}/token"))
        .body(Body::empty())
        .unwrap()
}

async fn userinfo(State(idp): State<Arc<Idp>>, headers: HeaderMap) -> Response {
    idp.userinfo_calls.lock().unwrap().push(headers);
    let (status, ctype, body) = idp.userinfo.lock().unwrap().clone().unwrap();
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, ctype)
        .body(Body::from(body))
        .unwrap()
}

async fn jwks(State(idp): State<Arc<Idp>>) -> Json<Value> {
    if idp.big_jwks.load(Ordering::SeqCst) {
        return Json(json!({ "keys": [], "padding": "x".repeat(2 << 20) }));
    }
    Json(json!({ "keys": *idp.jwks.lock().unwrap() }))
}

async fn token(
    State(idp): State<Arc<Idp>>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> (StatusCode, Json<Value>) {
    idp.token_calls
        .lock()
        .unwrap()
        .push((headers, form.clone()));
    // A code works once.
    let spec = form
        .get("code")
        .and_then(|c| idp.codes.lock().unwrap().remove(c));
    let Some(spec) = spec else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"invalid_grant"})),
        );
    };
    let verifier = form.get("code_verifier").cloned().unwrap_or_default();
    let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, verifier.as_bytes());
    if B64.encode(digest.as_ref()) != spec.challenge {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"invalid_grant"})),
        );
    }
    let id_token = idp.sign(&spec);
    idp.last_id_token.lock().unwrap().clone_from(&id_token);
    (
        StatusCode::OK,
        Json(json!({"access_token":ACCESS_TOKEN,"token_type":"Bearer","id_token": id_token})),
    )
}

async fn start_idp() -> Arc<Idp> {
    let rng = SystemRandom::new();
    let ed =
        Ed25519KeyPair::from_pkcs8(Ed25519KeyPair::generate_pkcs8(&rng).unwrap().as_ref()).unwrap();
    let ed2 =
        Ed25519KeyPair::from_pkcs8(Ed25519KeyPair::generate_pkcs8(&rng).unwrap().as_ref()).unwrap();
    let rsa = RsaKeyPair::generate(KeySize::Rsa2048).unwrap();
    let comps = aws_lc_rs::rsa::PublicKeyComponents::<Vec<u8>>::from(rsa.public_key());
    let keys = vec![
        jwk_ed("k1", &ed),
        json!({"kty":"RSA","use":"sig","alg":"RS256","kid":"r1","n":B64.encode(&comps.n),"e":B64.encode(&comps.e)}),
    ];
    let idp = Arc::new(Idp {
        url: Mutex::new(String::new()),
        ed,
        ed2,
        rsa,
        jwks: Mutex::new(keys),
        codes: Mutex::default(),
        discovery_hits: AtomicUsize::new(0),
        jwks_uri: Mutex::default(),
        token_uri: Mutex::default(),
        big_jwks: std::sync::atomic::AtomicBool::new(false),
        token_calls: Mutex::default(),
        userinfo: Mutex::default(),
        userinfo_uri: Mutex::default(),
        userinfo_calls: Mutex::default(),
        end_session: Mutex::default(),
        last_id_token: Mutex::default(),
        down: std::sync::atomic::AtomicBool::new(false),
    });
    let app = Router::new()
        .route("/.well-known/openid-configuration", get(discovery))
        .route("/jwks", get(jwks))
        .route("/token", post(token))
        .route("/token-moved", post(token_moved))
        .route("/userinfo", get(userinfo))
        .with_state(idp.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    *idp.url.lock().unwrap() = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    idp
}

fn config(issuer: &str) -> OidcConfig {
    OidcConfig {
        name: None,
        issuer: issuer.to_string(),
        client_id: CLIENT_ID.into(),
        client_secret: Some(CLIENT_SECRET.into()),
        scopes: vec!["profile".into(), "email".into(), "groups".into()],
        public_url: PUBLIC_URL.into(),
        groups_claim: "groups".into(),
        role_map: vec![
            (Role::Admin, "wayhouse-admins".into()),
            (Role::Operator, "wayhouse-ops".into()),
            (Role::Viewer, "wayhouse-viewers".into()),
        ],
        display_claim: "preferred_username".into(),
        session_max_age: Duration::from_secs(28800),
        clock_skew: Duration::from_secs(60),
        allow_insecure_loopback: true,
        state_keys: vec![[7u8; 32]],
        allow_file: None,
    }
}

fn app(idp: &Idp) -> Router {
    let issuer = idp.url.lock().unwrap().clone();
    router(
        AppState::new(wayhouse_http::rotating::fixed("local-break-glass"))
            .with_oidc(Oidc::new(config(&issuer)), false),
    )
}

/// Like [`app`], with a login throttle that does not get in the way of a long sequence.
fn app_roomy(idp: &Idp) -> Router {
    let issuer = idp.url.lock().unwrap().clone();
    let limits = wayhouse_ui::login_limit::LoginLimits {
        per_ip: wayhouse_ui::login_limit::Bucket {
            burst: 1000,
            refill: Duration::from_millis(1),
        },
        ..Default::default()
    };
    router(
        AppState::new(wayhouse_http::rotating::fixed("local-break-glass"))
            .with_login_limits(limits)
            .with_oidc(Oidc::new(config(&issuer)), false),
    )
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

/// Claims a well-behaved provider would send for `nonce`.
fn good_claims(idp: &Idp, nonce: &str) -> Value {
    json!({"iss": *idp.url.lock().unwrap(), "sub":"u-1", "aud": CLIENT_ID,
           "exp": now()+300, "iat": now(), "nonce": nonce,
           "preferred_username":"alice", "groups":["wayhouse-admins"]})
}

async fn get_path(app: &Router, path: &str, cookie: Option<&str>) -> Response {
    let mut req = Request::get(path);
    if let Some(c) = cookie {
        req = req.header(header::COOKIE, c);
    }
    app.clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

fn set_cookies(resp: &Response) -> Vec<String> {
    resp.headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|v| v.to_str().unwrap().to_string())
        .collect()
}

fn cookie_pair(set: &str) -> String {
    set.split(';').next().unwrap().to_string()
}

fn location(resp: &Response) -> String {
    resp.headers()[header::LOCATION]
        .to_str()
        .unwrap()
        .to_string()
}

fn query(url: &str) -> HashMap<String, String> {
    url::form_urlencoded::parse(url.split_once('?').unwrap().1.as_bytes())
        .into_owned()
        .collect()
}

/// A login in progress: the cookie the browser holds and the parameters the provider saw.
struct Login {
    cookie: String,
    params: HashMap<String, String>,
}

async fn begin(app: &Router, path: &str) -> Login {
    let resp = get_path(app, path, None).await;
    assert!(
        resp.status().is_redirection(),
        "login redirects, got {}",
        resp.status()
    );
    let cookie = cookie_pair(&set_cookies(&resp)[0]);
    Login {
        cookie,
        params: query(&location(&resp)),
    }
}

fn register(idp: &Idp, login: &Login, code: &str, claims: Value, alg: Alg, kid: &'static str) {
    idp.codes.lock().unwrap().insert(
        code.into(),
        Spec {
            challenge: login.params["code_challenge"].clone(),
            claims,
            alg,
            kid,
        },
    );
}

async fn callback(app: &Router, login: &Login, code: &str, state: &str) -> Response {
    callback_at(app, "/ui/oidc", login, code, state).await
}

/// The callback of the provider whose routes start with `base` (`/ui/oidc` or `/ui/oidc/<name>`).
async fn callback_at(app: &Router, base: &str, login: &Login, code: &str, state: &str) -> Response {
    get_path(
        app,
        &format!("{base}/callback?code={code}&state={state}"),
        Some(&login.cookie),
    )
    .await
}

/// A full sign-in whose ID token is `edit(good claims)` signed with `alg`/`kid`.
async fn sign_in(
    app: &Router,
    idp: &Idp,
    alg: Alg,
    kid: &'static str,
    edit: impl FnOnce(&mut Value),
) -> Response {
    let login = begin(app, "/ui/oidc/login?return_to=/fleet").await;
    let mut claims = good_claims(idp, &login.params["nonce"]);
    edit(&mut claims);
    register(idp, &login, "c1", claims, alg, kid);
    callback(app, &login, "c1", &login.params["state"].clone()).await
}

fn assert_signed_in(resp: &Response) -> String {
    assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{:?}", resp.headers());
    let session = set_cookies(resp)
        .into_iter()
        .find(|c| c.starts_with("wayhouse_ui_session="))
        .expect("a session cookie");
    cookie_pair(&session)
}

fn assert_refused(resp: &Response, status: StatusCode) {
    assert_eq!(resp.status(), status);
    assert!(
        !set_cookies(resp)
            .iter()
            .any(|c| c.starts_with("wayhouse_ui_session=")),
        "no session on a refusal"
    );
}

async fn body_text(resp: Response) -> String {
    let b = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    String::from_utf8_lossy(&b).into_owned()
}

/// A proxy ends the TLS, so this process serves plain http while browsers use https.
#[tokio::test]
async fn an_https_public_url_marks_the_sso_session_cookie_secure() {
    let idp = start_idp().await;
    let mut c = config(&idp.url.lock().unwrap().clone());
    c.public_url = "https://console.example.com".into();
    let app = router(
        AppState::new(wayhouse_http::rotating::fixed("local-break-glass"))
            .with_oidc(Oidc::new(c), false),
    );
    let resp = sign_in(&app, &idp, Alg::Ed, "k1", |_| {}).await;
    let session = set_cookies(&resp)
        .into_iter()
        .find(|c| c.starts_with("wayhouse_ui_session="))
        .expect("a session cookie");
    assert!(session.contains("; Secure"), "{session}");
}

#[tokio::test]
async fn a_verified_sign_in_mints_an_ordinary_session() {
    let idp = start_idp().await;
    let app = app(&idp);
    let resp = sign_in(&app, &idp, Alg::Ed, "k1", |_| {}).await;
    let cookie = assert_signed_in(&resp);
    assert_eq!(location(&resp), "/fleet");
    let all = set_cookies(&resp);
    let session = all
        .iter()
        .find(|c| c.starts_with("wayhouse_ui_session="))
        .unwrap();
    assert!(session.contains("HttpOnly") && session.contains("SameSite=Lax"));
    assert!(
        !session.contains("Secure"),
        "plain-http localhost: {session}"
    );
    assert!(
        session.contains("Max-Age=28800"),
        "SSO sessions use the 8 h cap: {session}"
    );
    assert!(
        all.iter()
            .any(|c| c.starts_with("wayhouse_oidc=;") && c.contains("Max-Age=0")),
        "the login cookie is deleted"
    );
    let me = get_path(&app, "/ui/session", Some(&cookie)).await;
    assert_eq!(me.status(), StatusCode::OK);
    let me: Value = serde_json::from_str(&body_text(me).await).unwrap();
    assert_eq!(me["username"], "sso:alice");
    assert_eq!(me["role"], "admin");
}

#[tokio::test]
async fn the_code_exchange_carries_pkce_and_the_redirect_uri() {
    let idp = start_idp().await;
    let app = app(&idp);
    let resp = sign_in(&app, &idp, Alg::Ed, "k1", |_| {}).await;
    assert_signed_in(&resp);
    let calls = idp.token_calls.lock().unwrap();
    let (headers, form) = &calls[0];
    assert_eq!(form["grant_type"], "authorization_code");
    assert_eq!(
        form["redirect_uri"],
        format!("{PUBLIC_URL}/ui/oidc/callback")
    );
    assert!(form["code_verifier"].len() >= 43);
    assert!(
        headers.contains_key(header::AUTHORIZATION),
        "confidential client authenticates"
    );
}

#[tokio::test]
async fn the_authorization_request_is_code_flow_with_s256_state_and_nonce() {
    let idp = start_idp().await;
    let app = app(&idp);
    let login = begin(&app, "/ui/oidc/login").await;
    let p = &login.params;
    assert_eq!(p["response_type"], "code");
    assert_eq!(p["client_id"], CLIENT_ID);
    assert_eq!(p["code_challenge_method"], "S256");
    assert!(p["state"].len() >= 16 && p["nonce"].len() >= 16);
    assert!(p["scope"].starts_with("openid"));
    assert_eq!(p["redirect_uri"], format!("{PUBLIC_URL}/ui/oidc/callback"));
    assert!(
        !login.cookie.contains(&p["nonce"]),
        "the sealed cookie does not show the nonce"
    );
}

#[tokio::test]
async fn rs256_tokens_verify_too() {
    let idp = start_idp().await;
    let app = app(&idp);
    let resp = sign_in(&app, &idp, Alg::Rs, "r1", |_| {}).await;
    assert_signed_in(&resp);
}

#[tokio::test]
async fn the_highest_mapped_role_wins() {
    let idp = start_idp().await;
    let app = app(&idp);
    let resp = sign_in(&app, &idp, Alg::Ed, "k1", |c| {
        c["groups"] = json!(["wayhouse-viewers", "wayhouse-ops", "other"]);
    })
    .await;
    let cookie = assert_signed_in(&resp);
    let me: Value =
        serde_json::from_str(&body_text(get_path(&app, "/ui/session", Some(&cookie)).await).await)
            .unwrap();
    assert_eq!(me["role"], "operator");
}

#[tokio::test]
async fn a_space_separated_group_claim_works() {
    let idp = start_idp().await;
    let app = app(&idp);
    let resp = sign_in(&app, &idp, Alg::Ed, "k1", |c| {
        c["groups"] = json!("x wayhouse-viewers y")
    })
    .await;
    assert_signed_in(&resp);
}

#[tokio::test]
async fn no_mapped_group_means_no_login() {
    for groups in [
        json!(["other"]),
        json!([]),
        Value::Null,
        json!(42),
        json!("wayhouse-adminsX"),
    ] {
        let idp = start_idp().await;
        let app = app(&idp);
        let resp = sign_in(&app, &idp, Alg::Ed, "k1", |c| c["groups"] = groups.clone()).await;
        assert_refused(&resp, StatusCode::FORBIDDEN);
    }
    // And with the claim missing altogether.
    let idp = start_idp().await;
    let app = app(&idp);
    let resp = sign_in(&app, &idp, Alg::Ed, "k1", |c| {
        c.as_object_mut().unwrap().remove("groups");
    })
    .await;
    assert_refused(&resp, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn group_names_match_exactly_and_case_sensitively() {
    let idp = start_idp().await;
    let app = app(&idp);
    let resp = sign_in(&app, &idp, Alg::Ed, "k1", |c| {
        c["groups"] = json!(["Wayhouse-Admins"])
    })
    .await;
    assert_refused(&resp, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_forged_or_missing_state_is_refused() {
    let idp = start_idp().await;
    let app = app(&idp);
    let login = begin(&app, "/ui/oidc/login").await;
    register(
        &idp,
        &login,
        "c1",
        good_claims(&idp, &login.params["nonce"]),
        Alg::Ed,
        "k1",
    );
    assert_refused(
        &callback(&app, &login, "c1", "forged").await,
        StatusCode::BAD_REQUEST,
    );
    let none = get_path(&app, "/ui/oidc/callback?code=c1", Some(&login.cookie)).await;
    assert_refused(&none, StatusCode::BAD_REQUEST);
    assert!(
        idp.token_calls.lock().unwrap().is_empty(),
        "nothing reached the token endpoint"
    );
}

#[tokio::test]
async fn a_callback_without_the_login_cookie_is_refused() {
    let idp = start_idp().await;
    let app = app(&idp);
    let login = begin(&app, "/ui/oidc/login").await;
    register(
        &idp,
        &login,
        "c1",
        good_claims(&idp, &login.params["nonce"]),
        Alg::Ed,
        "k1",
    );
    let state = &login.params["state"];
    let resp = get_path(
        &app,
        &format!("/ui/oidc/callback?code=c1&state={state}"),
        None,
    )
    .await;
    assert_refused(&resp, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_tampered_cookie_or_one_sealed_with_another_key_is_refused() {
    let idp = start_idp().await;
    let app = app(&idp);
    let login = begin(&app, "/ui/oidc/login").await;
    register(
        &idp,
        &login,
        "c1",
        good_claims(&idp, &login.params["nonce"]),
        Alg::Ed,
        "k1",
    );
    let state = login.params["state"].clone();
    let (name, value) = login.cookie.split_once('=').unwrap();
    let mut flipped = value.to_string();
    let last = flipped.pop().unwrap();
    flipped.push(if last == 'A' { 'B' } else { 'A' });
    let tampered = Login {
        cookie: format!("{name}={flipped}"),
        params: HashMap::new(),
    };
    assert_refused(
        &callback(&app, &tampered, "c1", &state).await,
        StatusCode::BAD_REQUEST,
    );

    // Another instance with a different key cannot open it.
    let mut cfg = config(&idp.url.lock().unwrap());
    cfg.state_keys = vec![[9u8; 32]];
    let other =
        router(AppState::new(wayhouse_http::rotating::fixed("x")).with_oidc(Oidc::new(cfg), false));
    assert_refused(
        &callback(&other, &login, "c1", &state).await,
        StatusCode::BAD_REQUEST,
    );
}

#[tokio::test]
async fn a_second_instance_with_the_same_key_completes_the_login() {
    let idp = start_idp().await;
    let first = app(&idp);
    let second = app(&idp);
    let login = begin(&first, "/ui/oidc/login").await;
    register(
        &idp,
        &login,
        "c1",
        good_claims(&idp, &login.params["nonce"]),
        Alg::Ed,
        "k1",
    );
    let resp = callback(&second, &login, "c1", &login.params["state"].clone()).await;
    assert_signed_in(&resp);
}

#[tokio::test]
async fn a_rotated_key_list_still_opens_the_old_cookie() {
    let idp = start_idp().await;
    let old = app(&idp);
    let login = begin(&old, "/ui/oidc/login").await;
    register(
        &idp,
        &login,
        "c1",
        good_claims(&idp, &login.params["nonce"]),
        Alg::Ed,
        "k1",
    );
    let mut cfg = config(&idp.url.lock().unwrap());
    cfg.state_keys = vec![[8u8; 32], [7u8; 32]];
    let rotated =
        router(AppState::new(wayhouse_http::rotating::fixed("x")).with_oidc(Oidc::new(cfg), false));
    assert_signed_in(&callback(&rotated, &login, "c1", &login.params["state"].clone()).await);
}

#[tokio::test]
async fn a_replayed_code_is_refused() {
    let idp = start_idp().await;
    let app = app(&idp);
    let login = begin(&app, "/ui/oidc/login").await;
    register(
        &idp,
        &login,
        "c1",
        good_claims(&idp, &login.params["nonce"]),
        Alg::Ed,
        "k1",
    );
    let state = login.params["state"].clone();
    assert_signed_in(&callback(&app, &login, "c1", &state).await);
    assert_refused(
        &callback(&app, &login, "c1", &state).await,
        StatusCode::UNAUTHORIZED,
    );
}

#[tokio::test]
async fn bad_tokens_are_refused() {
    type Edit = Box<dyn FnOnce(&mut Value)>;
    let cases: Vec<(&str, Edit)> = vec![
        (
            "wrong nonce",
            Box::new(|c| c["nonce"] = json!("not-the-nonce")),
        ),
        (
            "wrong issuer",
            Box::new(|c| c["iss"] = json!("https://evil.example")),
        ),
        (
            "wrong audience",
            Box::new(|c| c["aud"] = json!("someone-else")),
        ),
        (
            "extra audience",
            Box::new(|c| c["aud"] = json!([CLIENT_ID, "other-rp"])),
        ),
        ("expired", Box::new(|c| c["exp"] = json!(now() - 3600))),
        (
            "issued in the future",
            Box::new(|c| c["iat"] = json!(now() + 3600)),
        ),
        (
            "no subject",
            Box::new(|c| {
                c.as_object_mut().unwrap().remove("sub");
            }),
        ),
    ];
    for (name, edit) in cases {
        let idp = start_idp().await;
        let app = app(&idp);
        let resp = sign_in(&app, &idp, Alg::Ed, "k1", edit).await;
        assert!(
            resp.status() == StatusCode::UNAUTHORIZED
                && !set_cookies(&resp)
                    .iter()
                    .any(|c| c.starts_with("wayhouse_ui_session=")),
            "{name}: {}",
            resp.status()
        );
    }
}

#[tokio::test]
async fn a_little_clock_skew_is_tolerated() {
    let idp = start_idp().await;
    let app = app(&idp);
    let resp = sign_in(&app, &idp, Alg::Ed, "k1", |c| {
        c["exp"] = json!(now() - 30);
        c["iat"] = json!(now() + 30);
    })
    .await;
    assert_signed_in(&resp);
}

#[tokio::test]
async fn algorithm_confusion_is_refused() {
    for alg in [Alg::Hs256, Alg::None] {
        let idp = start_idp().await;
        let app = app(&idp);
        let resp = sign_in(&app, &idp, alg, "k1", |_| {}).await;
        assert_refused(&resp, StatusCode::UNAUTHORIZED);
    }
}

#[tokio::test]
async fn a_token_signed_by_an_unknown_key_is_refused() {
    let idp = start_idp().await;
    let app = app(&idp);
    // `k2` is not in the key set, and refreshing finds nothing new either.
    let resp = sign_in(&app, &idp, Alg::Ed, "k2", |_| {}).await;
    assert_refused(&resp, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_rotated_signing_key_is_picked_up_once_and_a_flood_does_not_refetch() {
    let idp = start_idp().await;
    let issuer = idp.url.lock().unwrap().clone();
    let oidc = Oidc::new(config(&issuer)).with_refresh_gap(Duration::from_secs(1));
    // The limiter is not what is under test here, so give it room for the flood below.
    let limits = wayhouse_ui::login_limit::LoginLimits {
        per_ip: wayhouse_ui::login_limit::Bucket {
            burst: 1000,
            refill: Duration::from_millis(1),
        },
        ..Default::default()
    };
    let app = router(
        AppState::new(wayhouse_http::rotating::fixed("x"))
            .with_login_limits(limits)
            .with_oidc(oidc, false),
    );
    assert_signed_in(&sign_in(&app, &idp, Alg::Ed, "k1", |_| {}).await);
    let before = idp.discovery_hits.load(Ordering::SeqCst);
    assert_eq!(before, 1);
    // The provider rotates: k2 appears in its key set (after the refresh pause has passed).
    tokio::time::sleep(Duration::from_millis(1100)).await;
    idp.jwks.lock().unwrap().push(jwk_ed("k2", &idp.ed2));
    assert_signed_in(&sign_in(&app, &idp, Alg::Ed, "k2", |_| {}).await);
    assert_eq!(idp.discovery_hits.load(Ordering::SeqCst), 2, "one refresh");
    // A flood of tokens naming a key that does not exist costs no further fetches.
    for _ in 0..4 {
        assert_refused(
            &sign_in(&app, &idp, Alg::Ed, "nope", |_| {}).await,
            StatusCode::UNAUTHORIZED,
        );
    }
    assert_eq!(idp.discovery_hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn the_provider_saying_no_gives_one_generic_page() {
    let idp = start_idp().await;
    let app = app(&idp);
    let login = begin(&app, "/ui/oidc/login").await;
    let state = &login.params["state"];
    let resp = get_path(
        &app,
        &format!(
            "/ui/oidc/callback?error=access_denied&error_description=secret-reason&state={state}"
        ),
        Some(&login.cookie),
    )
    .await;
    assert_refused(&resp, StatusCode::UNAUTHORIZED);
    let text = body_text(resp).await;
    assert!(text.contains("Sign-in failed"));
    assert!(!text.contains("access_denied") && !text.contains("secret-reason"));
}

#[tokio::test]
async fn return_to_cannot_leave_the_site() {
    for bad in ["//evil.example", "https://evil.example/x", "/%5Cevil"] {
        let idp = start_idp().await;
        let app = app(&idp);
        let login = begin(
            &app,
            &format!("/ui/oidc/login?return_to={}", bad.replace('/', "%2F")),
        )
        .await;
        register(
            &idp,
            &login,
            "c1",
            good_claims(&idp, &login.params["nonce"]),
            Alg::Ed,
            "k1",
        );
        let resp = callback(&app, &login, "c1", &login.params["state"].clone()).await;
        assert_signed_in(&resp);
        let to = location(&resp);
        assert!(to == "/" || to == "/%5Cevil", "{bad} -> {to}");
    }
}

#[tokio::test]
async fn the_sso_session_is_a_new_id_each_time_and_never_the_login_cookie() {
    let idp = start_idp().await;
    let app = app(&idp);
    let a = assert_signed_in(&sign_in(&app, &idp, Alg::Ed, "k1", |_| {}).await);
    let b = assert_signed_in(&sign_in(&app, &idp, Alg::Ed, "k1", |_| {}).await);
    assert_ne!(a, b);
}

#[tokio::test]
async fn login_while_the_provider_is_down_is_503_and_password_login_still_works() {
    let dead = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", l.local_addr().unwrap())
    };
    let app = router(
        AppState::new(wayhouse_http::rotating::fixed("local-break-glass"))
            .with_oidc(Oidc::new(config(&dead)), false),
    );
    let resp = get_path(&app, "/ui/oidc/login", None).await;
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let local = app
        .clone()
        .oneshot(
            Request::post("/ui/login")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"password":"local-break-glass"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(local.status(), StatusCode::OK);
}

#[tokio::test]
async fn a_private_issuer_is_refused_without_connecting() {
    let mut cfg = config("https://169.254.169.254");
    cfg.allow_insecure_loopback = false;
    let app =
        router(AppState::new(wayhouse_http::rotating::fixed("x")).with_oidc(Oidc::new(cfg), false));
    assert_eq!(
        get_path(&app, "/ui/oidc/login", None).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
}

#[tokio::test]
async fn with_sso_as_the_only_login_the_password_route_is_off_and_nothing_is_open() {
    let idp = start_idp().await;
    let issuer = idp.url.lock().unwrap().clone();
    let app = router(AppState::new(None).with_oidc(Oidc::new(config(&issuer)), true));
    let resp = app
        .clone()
        .oneshot(
            Request::post("/ui/login")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"password":"anything"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        get_path(&app, "/ui/session", None).await.status(),
        StatusCode::UNAUTHORIZED
    );
    let resp = sign_in(&app, &idp, Alg::Ed, "k1", |_| {}).await;
    let cookie = assert_signed_in(&resp);
    assert_eq!(
        get_path(&app, "/ui/session", Some(&cookie)).await.status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn the_callback_is_throttled_per_address() {
    let idp = start_idp().await;
    let app = app(&idp);
    let mut last = StatusCode::OK;
    for _ in 0..30 {
        last = get_path(&app, "/ui/oidc/callback?code=x&state=y", None)
            .await
            .status();
    }
    assert_eq!(last, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn status_tells_the_login_page_whether_sso_is_on() {
    let idp = start_idp().await;
    let status =
        |resp| async move { serde_json::from_str::<Value>(&body_text(resp).await).unwrap() };
    let on = status(get_path(&app(&idp), "/ui/oidc/status", None).await).await;
    assert_eq!(
        on,
        json!({"enabled":true,"local":true,"username":false,"providers":[{"name":"","label":"SSO","login":"/ui/oidc/login"}]})
    );
    let off = status(get_path(&router(AppState::new(None)), "/ui/oidc/status", None).await).await;
    assert_eq!(
        off,
        json!({"enabled":false,"local":true,"username":false,"providers":[]})
    );
    // With a users file the login needs a name, so the page has to ask for one.
    let users = AppState::new(None).with_users(std::collections::HashMap::new());
    let users = status(get_path(&router(users), "/ui/oidc/status", None).await).await;
    assert_eq!(users["username"], json!(true));
    let issuer = idp.url.lock().unwrap().clone();
    let only = router(AppState::new(None).with_oidc(Oidc::new(config(&issuer)), true));
    let only = status(get_path(&only, "/ui/oidc/status", None).await).await;
    assert_eq!(
        (only["enabled"].clone(), only["local"].clone()),
        (json!(true), json!(false))
    );
    let gone = get_path(&router(AppState::new(None)), "/ui/oidc/login", None).await;
    assert_eq!(gone.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn endpoints_in_the_discovery_document_are_checked_too() {
    for which in ["jwks", "token"] {
        let idp = start_idp().await;
        let bad = Some("http://169.254.169.254/x".to_string());
        if which == "jwks" {
            *idp.jwks_uri.lock().unwrap() = bad;
        } else {
            *idp.token_uri.lock().unwrap() = bad;
        }
        let app = app(&idp);
        let resp = get_path(&app, "/ui/oidc/login", None).await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE, "{which}");
    }
}

#[tokio::test]
async fn an_oversize_provider_answer_is_cut_off() {
    let idp = start_idp().await;
    idp.big_jwks.store(true, Ordering::SeqCst);
    let app = app(&idp);
    assert_eq!(
        get_path(&app, "/ui/oidc/login", None).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
}

#[tokio::test]
async fn a_callback_naming_another_issuer_is_refused() {
    let idp = start_idp().await;
    let app = app(&idp);
    let login = begin(&app, "/ui/oidc/login").await;
    register(
        &idp,
        &login,
        "c1",
        good_claims(&idp, &login.params["nonce"]),
        Alg::Ed,
        "k1",
    );
    let state = &login.params["state"];
    let resp = get_path(
        &app,
        &format!("/ui/oidc/callback?code=c1&state={state}&iss=https%3A%2F%2Fevil.example"),
        Some(&login.cookie),
    )
    .await;
    assert_refused(&resp, StatusCode::BAD_REQUEST);
    assert!(idp.token_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_token_for_another_authorized_party_is_refused() {
    let idp = start_idp().await;
    let app = app(&idp);
    let resp = sign_in(&app, &idp, Alg::Ed, "k1", |c| {
        c["aud"] = json!([CLIENT_ID]);
        c["azp"] = json!("someone-else");
    })
    .await;
    assert_refused(&resp, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_malformed_callback_query_gets_the_generic_page_and_drops_the_cookie() {
    let idp = start_idp().await;
    let app = app(&idp);
    let login = begin(&app, "/ui/oidc/login").await;
    let resp = get_path(
        &app,
        "/ui/oidc/callback?state=a&state=b",
        Some(&login.cookie),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert!(set_cookies(&resp)
        .iter()
        .any(|c| c.starts_with("wayhouse_oidc=;")));
    assert!(body_text(resp).await.contains("Sign-in failed"));
}

fn app_with_allow(idp: &Idp, yaml: &str) -> (Router, tempfile::TempDir, Arc<Oidc>) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("allow.yaml");
    std::fs::write(&file, yaml).unwrap();
    let issuer = idp.url.lock().unwrap().clone();
    let mut cfg = config(&issuer);
    cfg.allow_file = Some(file);
    let oidc = Oidc::new(cfg);
    oidc.reload_allow().unwrap();
    let state = AppState::new(wayhouse_http::rotating::fixed("x")).with_oidc(oidc, false);
    let oidc = state.oidc[0].clone();
    (router(state), dir, oidc)
}

#[tokio::test]
async fn with_an_allow_file_only_listed_users_get_in() {
    let idp = start_idp().await;
    let issuer = idp.url.lock().unwrap().clone();
    let (app, _d, _o) = app_with_allow(&idp, &format!("users:\n  - {{iss: {issuer}, sub: u-1}}\n"));
    assert_signed_in(&sign_in(&app, &idp, Alg::Ed, "k1", |_| {}).await);
    let resp = sign_in(&app, &idp, Alg::Ed, "k1", |c| c["sub"] = json!("u-2")).await;
    assert_refused(&resp, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn the_allow_file_lowers_the_role_and_a_group_is_still_needed() {
    let idp = start_idp().await;
    let issuer = idp.url.lock().unwrap().clone();
    let (app, _d, _o) = app_with_allow(
        &idp,
        &format!("users:\n  - {{iss: {issuer}, sub: u-1, role: viewer}}\n"),
    );
    let cookie = assert_signed_in(&sign_in(&app, &idp, Alg::Ed, "k1", |_| {}).await);
    let me: Value =
        serde_json::from_str(&body_text(get_path(&app, "/ui/session", Some(&cookie)).await).await)
            .unwrap();
    assert_eq!(me["role"], "viewer");
    // Listed but in no mapped group: still refused.
    let resp = sign_in(&app, &idp, Alg::Ed, "k1", |c| {
        c["groups"] = json!(["other"])
    })
    .await;
    assert_refused(&resp, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn an_email_entry_needs_a_verified_email_in_the_token() {
    let idp = start_idp().await;
    let (app, _d, _o) = app_with_allow(&idp, "users:\n  - {email: alice@example.com}\n");
    let resp = sign_in(&app, &idp, Alg::Ed, "k1", |c| {
        c["email"] = json!("alice@example.com")
    })
    .await;
    assert_refused(&resp, StatusCode::FORBIDDEN);
    let resp = sign_in(&app, &idp, Alg::Ed, "k1", |c| {
        c["email"] = json!("alice@example.com");
        c["email_verified"] = json!(true);
    })
    .await;
    assert_signed_in(&resp);
}

#[tokio::test]
async fn a_reload_picks_up_changes_and_a_broken_file_keeps_the_old_list() {
    let idp = start_idp().await;
    let issuer = idp.url.lock().unwrap().clone();
    let (app, dir, oidc) = app_with_allow(&idp, "users: []\n");
    assert_refused(
        &sign_in(&app, &idp, Alg::Ed, "k1", |_| {}).await,
        StatusCode::FORBIDDEN,
    );
    let file = dir.path().join("allow.yaml");
    std::fs::write(&file, format!("users:\n  - {{iss: {issuer}, sub: u-1}}\n")).unwrap();
    oidc.reload_allow().unwrap();
    assert_signed_in(&sign_in(&app, &idp, Alg::Ed, "k1", |_| {}).await);
    std::fs::write(&file, "not: [valid").unwrap();
    assert!(oidc.reload_allow().is_err());
    assert_signed_in(&sign_in(&app, &idp, Alg::Ed, "k1", |_| {}).await);
}

/// A controller that only knows `/ui/sessions/{name}`: the records, nothing else.
type Records = Arc<Mutex<HashMap<String, Value>>>;

async fn start_session_controller() -> (String, Arc<Mutex<HashMap<String, Value>>>) {
    let (url, records, _) = start_slow_controller().await;
    (url, records)
}

/// A session controller whose reads wait as many milliseconds as the returned cell says.
async fn start_slow_controller() -> (
    String,
    Arc<Mutex<HashMap<String, Value>>>,
    Arc<std::sync::atomic::AtomicU64>,
) {
    use axum::extract::Path;
    let delay = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let d = delay.clone();
    let records = Records::default();
    let app = Router::new()
        .route(
            "/ui/sessions/{name}",
            get(
                |State(r): State<Records>, Path(n): Path<String>| async move {
                    match r.lock().unwrap().get(&n) {
                        Some(v) => (StatusCode::OK, Json(v.clone())),
                        None => (StatusCode::NOT_FOUND, Json(Value::Null)),
                    }
                },
            )
            .put(
                |State(r): State<Records>, Path(n): Path<String>, Json(v): Json<Value>| async move {
                    r.lock().unwrap().insert(n, v);
                    StatusCode::NO_CONTENT
                },
            )
            .delete(
                |State(r): State<Records>, Path(n): Path<String>| async move {
                    r.lock().unwrap().remove(&n);
                    StatusCode::NO_CONTENT
                },
            ),
        )
        .with_state(records.clone())
        .layer(axum::middleware::from_fn(
            move |req: axum::extract::Request, next: axum::middleware::Next| {
                let wait = d.load(Ordering::SeqCst);
                async move {
                    if req.method() == axum::http::Method::GET {
                        tokio::time::sleep(Duration::from_millis(wait)).await;
                    }
                    next.run(req).await
                }
            },
        ));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (format!("http://{addr}"), records, delay)
}

fn app_sharing(idp: &Idp, controller: &str) -> Router {
    let issuer = idp.url.lock().unwrap().clone();
    router(
        AppState::new(wayhouse_http::rotating::fixed("local-break-glass"))
            .with_oidc(Oidc::new(config(&issuer)), false)
            .with_controller(controller.to_owned(), None)
            .with_shared_sessions(),
    )
}

async fn role_of(app: &Router, cookie: &str) -> Option<String> {
    let resp = get_path(app, "/ui/session", Some(cookie)).await;
    if resp.status() != StatusCode::OK {
        return None;
    }
    let v: Value = serde_json::from_str(&body_text(resp).await).unwrap();
    v["role"].as_str().map(str::to_owned)
}

#[tokio::test]
async fn a_shared_sso_session_works_on_another_replica_and_ends_on_logout() {
    let idp = start_idp().await;
    let (controller, records) = start_session_controller().await;
    let (first, second) = (
        app_sharing(&idp, &controller),
        app_sharing(&idp, &controller),
    );
    let cookie = assert_signed_in(&sign_in(&first, &idp, Alg::Ed, "k1", |_| {}).await);
    assert_eq!(
        records.lock().unwrap().len(),
        1,
        "the session is in the controller"
    );
    let id = cookie.trim_start_matches("wayhouse_ui_session=");
    assert!(
        !records.lock().unwrap().keys().any(|k| k.contains(id)),
        "named by a hash, never the cookie value"
    );
    assert_eq!(role_of(&second, &cookie).await.as_deref(), Some("admin"));

    let req = Request::post("/ui/logout")
        .header(header::COOKIE, &cookie)
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        first.clone().oneshot(req).await.unwrap().status(),
        StatusCode::OK
    );
    assert!(
        records.lock().unwrap().is_empty(),
        "logout deletes the record"
    );
    assert_eq!(role_of(&first, &cookie).await, None);
}

fn serve_userinfo(idp: &Idp, status: u16, ctype: &'static str, body: &Value) {
    *idp.userinfo.lock().unwrap() = Some((status, ctype, body.to_string()));
}

/// Claims without groups or a display name, as a provider that keeps them at UserInfo sends.
fn bare(c: &mut Value) {
    c.as_object_mut().unwrap().remove("groups");
    c.as_object_mut().unwrap().remove("preferred_username");
}

#[tokio::test]
async fn groups_missing_from_the_token_are_read_from_userinfo() {
    let idp = start_idp().await;
    serve_userinfo(
        &idp,
        200,
        "application/json; charset=utf-8",
        &json!({"sub":"u-1","groups":["wayhouse-ops"],"preferred_username":"bob"}),
    );
    let app = app(&idp);
    let cookie = assert_signed_in(&sign_in(&app, &idp, Alg::Ed, "k1", bare).await);
    let me: Value =
        serde_json::from_str(&body_text(get_path(&app, "/ui/session", Some(&cookie)).await).await)
            .unwrap();
    assert_eq!(
        (me["role"].as_str(), me["username"].as_str()),
        (Some("operator"), Some("sso:bob"))
    );
    let calls = idp.userinfo_calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0][header::AUTHORIZATION],
        "Bearer at-9f3c7e51-distinct-access-token",
        "the access token, nothing else"
    );
}

#[tokio::test]
async fn a_userinfo_answer_for_another_subject_is_refused_even_when_groups_were_in_the_token() {
    let idp = start_idp().await;
    serve_userinfo(
        &idp,
        200,
        "application/json",
        &json!({"sub":"someone-else","groups":["wayhouse-admins"]}),
    );
    let app = app(&idp);
    // Groups are in the token; only the display name is missing, which still asks UserInfo.
    let resp = sign_in(&app, &idp, Alg::Ed, "k1", |c| {
        c.as_object_mut().unwrap().remove("preferred_username");
    })
    .await;
    assert_refused(&resp, StatusCode::UNAUTHORIZED);
    let resp = sign_in(&app, &idp, Alg::Ed, "k1", bare).await;
    assert_refused(&resp, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn no_group_in_either_place_is_still_default_deny() {
    let idp = start_idp().await;
    serve_userinfo(
        &idp,
        200,
        "application/json",
        &json!({"sub":"u-1","name":"x"}),
    );
    let app = app(&idp);
    assert_refused(
        &sign_in(&app, &idp, Alg::Ed, "k1", bare).await,
        StatusCode::FORBIDDEN,
    );
}

#[tokio::test]
async fn a_failing_or_signed_userinfo_costs_the_login_only_when_groups_are_missing() {
    let idp = start_idp().await;
    let app = app_roomy(&idp);
    for (status, ctype, body) in [
        (500, "application/json", json!({})),
        (200, "application/jwt", json!("eyJ.x.y")),
        (
            200,
            "text/html",
            json!({"sub":"u-1","groups":["wayhouse-admins"]}),
        ),
    ] {
        serve_userinfo(&idp, status, ctype, &body);
        assert_refused(
            &sign_in(&app, &idp, Alg::Ed, "k1", bare).await,
            StatusCode::SERVICE_UNAVAILABLE,
        );
        // Groups came in the token: only the display name is lost, the login goes through.
        let resp = sign_in(&app, &idp, Alg::Ed, "k1", |c| {
            c.as_object_mut().unwrap().remove("preferred_username");
        })
        .await;
        assert_signed_in(&resp);
    }
}

#[tokio::test]
async fn userinfo_is_not_asked_when_the_token_has_what_is_needed_and_never_overrides_it() {
    let idp = start_idp().await;
    serve_userinfo(
        &idp,
        200,
        "application/json",
        &json!({"sub":"u-1","groups":["wayhouse-admins"],"preferred_username":"mallory"}),
    );
    let app = app(&idp);
    assert_signed_in(&sign_in(&app, &idp, Alg::Ed, "k1", |_| {}).await);
    assert!(
        idp.userinfo_calls.lock().unwrap().is_empty(),
        "nothing missing, nothing asked"
    );
    // Display name missing: asked, but the token's viewer group is not replaced by UserInfo's admin.
    let cookie = assert_signed_in(
        &sign_in(&app, &idp, Alg::Ed, "k1", |c| {
            c["groups"] = json!(["wayhouse-viewers"]);
            c.as_object_mut().unwrap().remove("preferred_username");
        })
        .await,
    );
    let me: Value =
        serde_json::from_str(&body_text(get_path(&app, "/ui/session", Some(&cookie)).await).await)
            .unwrap();
    assert_eq!(me["role"], "viewer");
    assert_eq!(me["username"], "sso:mallory");
}

#[tokio::test]
async fn a_userinfo_endpoint_on_a_private_address_makes_the_provider_unusable() {
    let idp = start_idp().await;
    serve_userinfo(&idp, 200, "application/json", &json!({"sub":"u-1"}));
    *idp.userinfo_uri.lock().unwrap() = Some("http://169.254.169.254/userinfo".into());
    let app = app(&idp);
    let resp = get_path(&app, "/ui/oidc/login", None).await;
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
}

/// An app whose display name comes from `email` and whose allow-file lists a person by email.
fn app_email_display(idp: &Idp) -> (Router, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("allow.yaml");
    std::fs::write(&file, "users:\n  - {email: carol@example.com}\n").unwrap();
    let issuer = idp.url.lock().unwrap().clone();
    let mut cfg = config(&issuer);
    cfg.display_claim = "email".into();
    cfg.allow_file = Some(file);
    let oidc = Oidc::new(cfg);
    oidc.reload_allow().unwrap();
    let limits = wayhouse_ui::login_limit::LoginLimits {
        per_ip: wayhouse_ui::login_limit::Bucket {
            burst: 1000,
            refill: Duration::from_millis(1),
        },
        ..Default::default()
    };
    let state = AppState::new(wayhouse_http::rotating::fixed("x"))
        .with_login_limits(limits)
        .with_oidc(oidc, false);
    (router(state), dir)
}

#[tokio::test]
async fn an_email_from_userinfo_never_arrives_without_its_verified_flag() {
    let idp = start_idp().await;
    let (app, _d) = app_email_display(&idp);
    // The token has the groups but no email at all; UserInfo has the address but not the flag.
    serve_userinfo(
        &idp,
        200,
        "application/json",
        &json!({"sub":"u-1","email":"carol@example.com"}),
    );
    let resp = sign_in(&app, &idp, Alg::Ed, "k1", |c| {
        c.as_object_mut().unwrap().remove("preferred_username");
    })
    .await;
    assert_refused(&resp, StatusCode::FORBIDDEN);
    // The token carries a verified flag but no address: UserInfo's address must not pair with it.
    serve_userinfo(
        &idp,
        200,
        "application/json",
        &json!({"sub":"u-1","email":"carol@example.com"}),
    );
    let resp = sign_in(&app, &idp, Alg::Ed, "k1", |c| {
        c.as_object_mut().unwrap().remove("preferred_username");
        c["email_verified"] = json!(true);
    })
    .await;
    assert_refused(&resp, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_verified_email_pair_from_userinfo_is_taken_together() {
    let idp = start_idp().await;
    let (app, _d) = app_email_display(&idp);
    serve_userinfo(
        &idp,
        200,
        "application/json",
        &json!({"sub":"u-1","email":"carol@example.com","email_verified":true}),
    );
    let resp = sign_in(&app, &idp, Alg::Ed, "k1", |c| {
        c.as_object_mut().unwrap().remove("preferred_username");
    })
    .await;
    let cookie = assert_signed_in(&resp);
    let me: Value =
        serde_json::from_str(&body_text(get_path(&app, "/ui/session", Some(&cookie)).await).await)
            .unwrap();
    assert_eq!(me["username"], "sso:carol@example.com");
}

// ---- several providers (#923, D7B) -------------------------------------------------------

/// An app with one named provider per `(name, idp, admin group)`; the password login stays on.
fn app_providers(providers: &[(&str, &Idp, &str)]) -> Router {
    let limits = wayhouse_ui::login_limit::LoginLimits {
        per_ip: wayhouse_ui::login_limit::Bucket {
            burst: 1000,
            refill: Duration::from_millis(1),
        },
        ..Default::default()
    };
    let mut state = AppState::new(wayhouse_http::rotating::fixed("local-break-glass"))
        .with_login_limits(limits);
    for (name, idp, admin_group) in providers {
        let issuer = idp.url.lock().unwrap().clone();
        let mut cfg = config(&issuer);
        cfg.name = Some((*name).to_string());
        cfg.role_map = vec![(Role::Admin, (*admin_group).to_string())];
        state = state.with_oidc(Oidc::new(cfg), false);
    }
    router(state)
}

/// A sign-in at the provider `name`, with the groups its map expects.
async fn sign_in_at(
    app: &Router,
    idp: &Idp,
    name: &str,
    edit: impl FnOnce(&mut Value),
) -> Response {
    let base = format!("/ui/oidc/{name}");
    let login = begin(app, &format!("{base}/login")).await;
    let mut claims = good_claims(idp, &login.params["nonce"]);
    edit(&mut claims);
    register(idp, &login, "c1", claims, Alg::Ed, "k1");
    callback_at(app, &base, &login, "c1", &login.params["state"].clone()).await
}

async fn who(app: &Router, cookie: &str) -> Value {
    serde_json::from_str(&body_text(get_path(app, "/ui/session", Some(cookie)).await).await)
        .unwrap()
}

#[tokio::test]
async fn each_provider_has_its_own_button_and_audit_prefix() {
    let (one, two) = (start_idp().await, start_idp().await);
    let app = app_providers(&[
        ("one", &one, "wayhouse-admins"),
        ("two", &two, "two-admins"),
    ]);
    let status: Value =
        serde_json::from_str(&body_text(get_path(&app, "/ui/oidc/status", None).await).await)
            .unwrap();
    assert_eq!(
        status["providers"],
        json!([
            {"name":"one","label":"one","login":"/ui/oidc/one/login"},
            {"name":"two","label":"two","login":"/ui/oidc/two/login"},
        ])
    );
    let c1 = assert_signed_in(&sign_in_at(&app, &one, "one", |_| {}).await);
    let c2 = assert_signed_in(
        &sign_in_at(&app, &two, "two", |c| c["groups"] = json!(["two-admins"])).await,
    );
    // The same user name at two providers stays two different audit names.
    assert_eq!(who(&app, &c1).await["username"], "sso:one:alice");
    assert_eq!(who(&app, &c2).await["username"], "sso:two:alice");
}

#[tokio::test]
async fn the_redirect_uri_names_the_provider() {
    let (one, two) = (start_idp().await, start_idp().await);
    let app = app_providers(&[
        ("one", &one, "wayhouse-admins"),
        ("two", &two, "wayhouse-admins"),
    ]);
    let login = begin(&app, "/ui/oidc/two/login").await;
    assert_eq!(
        login.params["redirect_uri"],
        format!("{PUBLIC_URL}/ui/oidc/two/callback")
    );
}

#[tokio::test]
async fn a_login_started_at_one_provider_is_refused_at_another() {
    let (one, two) = (start_idp().await, start_idp().await);
    let app = app_providers(&[
        ("one", &one, "wayhouse-admins"),
        ("two", &two, "wayhouse-admins"),
    ]);
    let login = begin(&app, "/ui/oidc/one/login").await;
    register(
        &one,
        &login,
        "c1",
        good_claims(&one, &login.params["nonce"]),
        Alg::Ed,
        "k1",
    );
    // The attacker sends the victim's browser to the other provider's callback (mix-up).
    let resp = callback_at(
        &app,
        "/ui/oidc/two",
        &login,
        "c1",
        &login.params["state"].clone(),
    )
    .await;
    assert_refused(&resp, StatusCode::BAD_REQUEST);
    assert!(
        two.token_calls.lock().unwrap().is_empty(),
        "no code went to the other provider"
    );
    assert!(
        one.token_calls.lock().unwrap().is_empty(),
        "and the code was not spent either"
    );
}

#[tokio::test]
async fn roles_come_from_each_providers_own_map() {
    let (one, two) = (start_idp().await, start_idp().await);
    let app = app_providers(&[
        ("one", &one, "wayhouse-admins"),
        ("two", &two, "two-admins"),
    ]);
    // `wayhouse-admins` means nothing at provider two.
    let resp = sign_in_at(&app, &two, "two", |_| {}).await;
    assert_refused(&resp, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn one_provider_down_does_not_take_the_other_with_it() {
    let (one, two) = (start_idp().await, start_idp().await);
    *one.url.lock().unwrap() = "http://127.0.0.1:1".into();
    let app = app_providers(&[
        ("one", &one, "wayhouse-admins"),
        ("two", &two, "wayhouse-admins"),
    ]);
    assert_eq!(
        get_path(&app, "/ui/oidc/one/login", None).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_signed_in(&sign_in_at(&app, &two, "two", |_| {}).await);
}

#[tokio::test]
async fn unknown_names_and_the_unnamed_route_are_404_when_providers_are_named() {
    let one = start_idp().await;
    let app = app_providers(&[("one", &one, "wayhouse-admins")]);
    for path in [
        "/ui/oidc/login",
        "/ui/oidc/callback",
        "/ui/oidc/nope/login",
        "/ui/oidc/nope/callback",
    ] {
        assert_eq!(
            get_path(&app, path, None).await.status(),
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
}

// ---- sign-out at the provider (RP-initiated logout) --------------------------------------

async fn post_logout(app: &Router, cookie: &str, uri: &str) -> Response {
    let req = Request::post(uri)
        .header(header::COOKIE, cookie)
        .body(Body::empty())
        .unwrap();
    app.clone().oneshot(req).await.unwrap()
}

#[tokio::test]
async fn logout_sends_the_browser_to_the_providers_end_session_endpoint() {
    let idp = start_idp().await;
    let end = format!("{}/logout", idp.url.lock().unwrap());
    *idp.end_session.lock().unwrap() = Some(end.clone());
    let app = app(&idp);
    let cookie = assert_signed_in(&sign_in(&app, &idp, Alg::Ed, "k1", |_| {}).await);

    // A `redirect` in the request is ignored: the target is the provider's, built server-side.
    let resp = post_logout(&app, &cookie, "/ui/logout?redirect=https://evil.example/").await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(set_cookies(&resp)
        .iter()
        .any(|c| c.starts_with("wayhouse_ui_session=;")));
    let v: Value = serde_json::from_str(&body_text(resp).await).unwrap();
    let url = v["redirect"].as_str().expect("a redirect").to_owned();
    assert!(url.starts_with(&format!("{end}?")), "{url}");
    let q = query(&url);
    assert_eq!(q["id_token_hint"], *idp.last_id_token.lock().unwrap());
    assert_eq!(q["client_id"], CLIENT_ID);
    assert_eq!(q["post_logout_redirect_uri"], format!("{PUBLIC_URL}/"));
    assert!(!q["state"].is_empty());
    assert_eq!(role_of(&app, &cookie).await, None, "the session is gone");
}

#[tokio::test]
async fn logout_without_an_end_session_endpoint_is_local_only() {
    let idp = start_idp().await;
    let app = app(&idp);
    let cookie = assert_signed_in(&sign_in(&app, &idp, Alg::Ed, "k1", |_| {}).await);
    let resp = post_logout(&app, &cookie, "/ui/logout").await;
    assert_eq!(body_text(resp).await, "ok");
    assert_eq!(role_of(&app, &cookie).await, None);
}

#[tokio::test]
async fn a_password_session_logout_is_local_only() {
    let idp = start_idp().await;
    *idp.end_session.lock().unwrap() = Some(format!("{}/logout", idp.url.lock().unwrap()));
    let app = app(&idp);
    let req = Request::post("/ui/login")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"password":"local-break-glass"}"#))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "password login works");
    let cookie = cookie_pair(
        &set_cookies(&resp)
            .into_iter()
            .find(|c| c.starts_with("wayhouse_ui_session="))
            .unwrap(),
    );
    assert_eq!(
        body_text(post_logout(&app, &cookie, "/ui/logout").await).await,
        "ok"
    );
}

#[tokio::test]
async fn each_provider_ends_its_own_session() {
    let (one, two) = (start_idp().await, start_idp().await);
    let end_two = format!("{}/bye", two.url.lock().unwrap());
    *two.end_session.lock().unwrap() = Some(end_two.clone());
    let app = app_providers(&[
        ("one", &one, "wayhouse-admins"),
        ("two", &two, "wayhouse-admins"),
    ]);
    let c_two = assert_signed_in(&sign_in_at(&app, &two, "two", |_| {}).await);
    let c_one = assert_signed_in(&sign_in_at(&app, &one, "one", |_| {}).await);
    let v: Value =
        serde_json::from_str(&body_text(post_logout(&app, &c_two, "/ui/logout").await).await)
            .unwrap();
    assert!(v["redirect"].as_str().unwrap().starts_with(&end_two));
    // Provider one advertises none: plain local sign-out.
    assert_eq!(
        body_text(post_logout(&app, &c_one, "/ui/logout").await).await,
        "ok"
    );
}

#[tokio::test]
async fn a_shared_session_ends_the_providers_session_from_another_replica() {
    let idp = start_idp().await;
    let end = format!("{}/logout", idp.url.lock().unwrap());
    *idp.end_session.lock().unwrap() = Some(end.clone());
    let (controller, records) = start_session_controller().await;
    let (first, second) = (
        app_sharing(&idp, &controller),
        app_sharing(&idp, &controller),
    );
    let cookie = assert_signed_in(&sign_in(&first, &idp, Alg::Ed, "k1", |_| {}).await);
    let jwt = idp.last_id_token.lock().unwrap().clone();
    assert!(
        !serde_json::to_string(&*records.lock().unwrap())
            .unwrap()
            .contains(&jwt),
        "the ID token is stored sealed, never as issued"
    );
    let v: Value =
        serde_json::from_str(&body_text(post_logout(&second, &cookie, "/ui/logout").await).await)
            .unwrap();
    assert_eq!(
        query(v["redirect"].as_str().expect("a redirect"))["id_token_hint"],
        jwt
    );
    assert_eq!(role_of(&second, &cookie).await, None);
}

#[tokio::test]
async fn a_browser_that_disconnects_during_logout_still_ends_the_session() {
    let idp = start_idp().await;
    *idp.end_session.lock().unwrap() = Some(format!("{}/logout", idp.url.lock().unwrap()));
    let (controller, records, delay) = start_slow_controller().await;
    let app = app_sharing(&idp, &controller);
    let cookie = assert_signed_in(&sign_in(&app, &idp, Alg::Ed, "k1", |_| {}).await);
    assert_eq!(records.lock().unwrap().len(), 1);
    delay.store(400, Ordering::SeqCst);
    // The browser gives up after 100 ms, while the controller is still answering the read.
    let gone = tokio::time::timeout(
        Duration::from_millis(100),
        post_logout(&app, &cookie, "/ui/logout"),
    )
    .await;
    assert!(gone.is_err(), "the request was still running");
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(
        records.lock().unwrap().is_empty(),
        "the session was revoked anyway"
    );
}

#[tokio::test]
async fn a_private_end_session_endpoint_is_ignored_not_fatal() {
    let idp = start_idp().await;
    *idp.end_session.lock().unwrap() = Some("http://10.0.0.5/logout".into());
    let app = app(&idp);
    let cookie = assert_signed_in(&sign_in(&app, &idp, Alg::Ed, "k1", |_| {}).await);
    assert_eq!(
        body_text(post_logout(&app, &cookie, "/ui/logout").await).await,
        "ok",
        "signing out of the console still works"
    );
    assert_eq!(role_of(&app, &cookie).await, None);
    // And the provider is still usable for the next sign-in.
    assert_signed_in(&sign_in(&app, &idp, Alg::Ed, "k1", |_| {}).await);
}

#[tokio::test]
async fn a_large_id_token_is_not_sent_as_a_hint() {
    let idp = start_idp().await;
    *idp.end_session.lock().unwrap() = Some(format!("{}/logout", idp.url.lock().unwrap()));
    let app = app(&idp);
    let cookie = assert_signed_in(
        &sign_in(&app, &idp, Alg::Ed, "k1", |c| {
            c["pad"] = json!("x".repeat(6000));
        })
        .await,
    );
    let v: Value =
        serde_json::from_str(&body_text(post_logout(&app, &cookie, "/ui/logout").await).await)
            .unwrap();
    let q = query(v["redirect"].as_str().expect("still a redirect"));
    assert!(!q.contains_key("id_token_hint"));
    assert_eq!(q["client_id"], CLIENT_ID);
}

// ---- negative tests for the threat list (T7, T13, T15) ------------------------------------

#[tokio::test]
async fn odd_group_claims_give_no_role() {
    // T7: a number, an object, nulls, an "overage" pointer and a missing claim are all
    // default deny; only strings in an array (or one space-separated string) count.
    let idp = start_idp().await;
    let app = app_roomy(&idp);
    for (what, groups) in [
        ("number", json!(7)),
        ("object", json!({"a": "wayhouse-admins"})),
        ("non-strings", json!([1, null, true])),
        ("bool", json!(true)),
        ("null", Value::Null),
    ] {
        let resp = sign_in(&app, &idp, Alg::Ed, "k1", |c| c["groups"] = groups).await;
        assert_refused(&resp, StatusCode::FORBIDDEN);
        assert!(!what.is_empty());
    }
    let overage = sign_in(&app, &idp, Alg::Ed, "k1", |c| {
        c.as_object_mut().unwrap().remove("groups");
        c["_claim_names"] = json!({"groups": "src1"});
    })
    .await;
    assert_refused(&overage, StatusCode::FORBIDDEN);
    // Strings among other junk still count.
    let mixed = sign_in(&app, &idp, Alg::Ed, "k1", |c| {
        c["groups"] = json!([1, "wayhouse-admins", null]);
    })
    .await;
    assert_signed_in(&mixed);
}

#[tokio::test]
async fn the_exchange_ceiling_holds_across_clients() {
    // T13: whoever asks, at most 60 code exchanges a minute reach the provider.
    let idp = start_idp().await;
    let app = app_roomy(&idp);
    let mut last = StatusCode::OK;
    for _ in 0..70 {
        let login = begin(&app, "/ui/oidc/login").await;
        // No code is registered at the provider, so each attempt is refused after its exchange.
        let state = login.params["state"].clone();
        last = callback(&app, &login, "nope", &state).await.status();
        if last == StatusCode::TOO_MANY_REQUESTS {
            break;
        }
    }
    assert_eq!(last, StatusCode::TOO_MANY_REQUESTS);
    let hits = idp.token_calls.lock().unwrap().len();
    assert!(hits <= 60, "{hits} exchanges reached the provider");
}

/// Collects what `tracing` writes while a test runs.
#[derive(Clone, Default)]
struct LogSink(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogSink {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogSink {
    type Writer = LogSink;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

#[tokio::test]
async fn no_secret_token_or_code_reaches_the_log_or_a_page() {
    // T15: sign in, fail to sign in in several ways, sign out; grep everything written.
    // A global subscriber: other tests in this binary run in parallel and have already told the
    // callsites nobody listens, which a thread-local one would not undo. What they log is
    // checked too (the client secret and the password must be in no line at all).
    let sink = LogSink::default();
    tracing::subscriber::set_global_default(
        tracing_subscriber::fmt()
            .with_writer(sink.clone())
            .with_max_level(tracing::Level::TRACE)
            .finish(),
    )
    .expect("no other test sets a subscriber");
    let idp = start_idp().await;
    *idp.end_session.lock().unwrap() = Some(format!("{}/logout", idp.url.lock().unwrap()));
    let app = app_roomy(&idp);
    let mut seen = Vec::new();

    // A good sign-in and sign-out.
    let resp = sign_in(&app, &idp, Alg::Ed, "k1", |_| {}).await;
    let cookie = assert_signed_in(&resp);
    let jwt = idp.last_id_token.lock().unwrap().clone();
    // (The sign-out answer carries the ID token as `id_token_hint` by design, so it is not in `seen`.)
    post_logout(&app, &cookie, "/ui/logout").await;

    // Refusals: bad nonce, wrong key, no group, replayed and unknown code.
    for edit in [
        (|c: &mut Value| c["nonce"] = json!("other")) as fn(&mut Value),
        |c| c["groups"] = json!([]),
    ] {
        let r = sign_in(&app, &idp, Alg::Ed, "k1", edit).await;
        seen.push(body_text(r).await);
    }
    let r = sign_in(&app, &idp, Alg::Ed, "unknown-kid", |_| {}).await;
    seen.push(body_text(r).await);
    // A code the provider rejects, sent with the right state, so the exchange really happens.
    let login = begin(&app, "/ui/oidc/login").await;
    let state = login.params["state"].clone();
    let r = callback(&app, &login, "secret-looking-code-123", &state).await;
    seen.push(body_text(r).await);

    let log = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
    assert!(!log.is_empty(), "something was logged");
    // What went to the token endpoint: the codes, the PKCE verifiers and the client login.
    let mut needles: Vec<(String, String)> = vec![
        ("client secret".into(), CLIENT_SECRET.into()),
        ("ID token".into(), jwt.clone()),
        (
            "ID token body".into(),
            jwt.split('.').nth(1).unwrap().into(),
        ),
        ("access token".into(), ACCESS_TOKEN.into()),
        ("code".into(), "secret-looking-code-123".into()),
        (
            "session cookie".into(),
            cookie.trim_start_matches("wayhouse_ui_session=").into(),
        ),
        ("password".into(), "local-break-glass".into()),
        (
            "code challenge".into(),
            login.params["code_challenge"].clone(),
        ),
        ("nonce".into(), login.params["nonce"].clone()),
    ];
    {
        let calls = idp.token_calls.lock().unwrap();
        assert!(calls.len() >= 3, "the exchanges happened");
        for (headers, form) in calls.iter() {
            for k in ["code", "code_verifier"] {
                needles.push((format!("token request {k}"), form[k].clone()));
            }
            let auth = headers
                .get(header::AUTHORIZATION)
                .expect("the client logs in to the token endpoint")
                .to_str()
                .unwrap();
            needles.push(("client login header".into(), auth.into()));
            needles.push((
                "client login (base64)".into(),
                auth.trim_start_matches("Basic ").into(),
            ));
        }
    }
    for (what, needle) in &needles {
        assert!(!needle.is_empty(), "{what} is empty");
        assert!(
            !log.contains(needle.as_str()),
            "{what} is in the log:\n{log}"
        );
        for page in &seen {
            assert!(!page.contains(needle.as_str()), "{what} is in a page");
        }
    }
}

// ---- tests behind the T4, T5 and T18 rows -------------------------------------------------

#[tokio::test]
async fn the_last_good_provider_settings_keep_working_while_it_is_down() {
    // T4: a provider that stops answering does not lock out the sign-ins its keys can verify.
    let idp = start_idp().await;
    let issuer = idp.url.lock().unwrap().clone();
    let oidc = Oidc::new(config(&issuer)).with_refresh_gap(Duration::from_millis(100));
    let app = router(
        AppState::new(wayhouse_http::rotating::fixed("x"))
            .with_login_limits(roomy())
            .with_oidc(oidc, false),
    );
    assert_signed_in(&sign_in(&app, &idp, Alg::Ed, "k1", |_| {}).await);
    tokio::time::sleep(Duration::from_millis(150)).await;
    idp.down.store(true, Ordering::SeqCst);
    // A token naming an unknown key forces a refresh, which fails: the old copy is used, so this
    // is a refused token (401), not "provider unavailable" (503), and a good token still works.
    assert_refused(
        &sign_in(&app, &idp, Alg::Ed, "new-key", |_| {}).await,
        StatusCode::UNAUTHORIZED,
    );
    assert_signed_in(&sign_in(&app, &idp, Alg::Ed, "k1", |_| {}).await);
    assert!(
        idp.discovery_hits.load(Ordering::SeqCst) >= 2,
        "a refresh was tried"
    );
}

fn roomy() -> wayhouse_ui::login_limit::LoginLimits {
    wayhouse_ui::login_limit::LoginLimits {
        per_ip: wayhouse_ui::login_limit::Bucket {
            burst: 1000,
            refill: Duration::from_millis(1),
        },
        ..Default::default()
    }
}

#[tokio::test]
async fn a_provider_endpoint_that_only_redirects_is_not_followed() {
    // T5: the token endpoint answers 307 to the real one (a loopback address the dev flag would
    // allow). Following redirects would make this sign-in work; the console refuses it.
    let idp = start_idp().await;
    let moved = format!("{}/token-moved", idp.url.lock().unwrap());
    *idp.token_uri.lock().unwrap() = Some(moved);
    let app = app_roomy(&idp);
    let resp = sign_in(&app, &idp, Alg::Ed, "k1", |_| {}).await;
    assert!(
        !set_cookies(&resp)
            .iter()
            .any(|c| c.starts_with("wayhouse_ui_session=")),
        "no session through a redirect"
    );
    assert!(
        idp.token_calls.lock().unwrap().is_empty(),
        "the real endpoint was never reached"
    );
}

#[tokio::test]
async fn a_private_issuer_is_never_connected_to() {
    // T5: the refusal is made before any connection, so the "provider" sees nothing.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut cfg = config(&format!("https://{}", listener.local_addr().unwrap()));
    cfg.allow_insecure_loopback = false;
    let app =
        router(AppState::new(wayhouse_http::rotating::fixed("x")).with_oidc(Oidc::new(cfg), false));
    assert_eq!(
        get_path(&app, "/ui/oidc/login", None).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    let seen = tokio::time::timeout(Duration::from_millis(300), listener.accept()).await;
    assert!(seen.is_err(), "something connected to the private address");
}

#[tokio::test]
async fn clock_skew_is_capped_whatever_is_configured() {
    // T18: even with a one hour setting, only five minutes of skew are forgiven.
    let idp = start_idp().await;
    let issuer = idp.url.lock().unwrap().clone();
    let mut cfg = config(&issuer);
    cfg.clock_skew = Duration::from_secs(3600);
    let app = router(
        AppState::new(wayhouse_http::rotating::fixed("x"))
            .with_login_limits(roomy())
            .with_oidc(Oidc::new(cfg), false),
    );
    let late = sign_in(&app, &idp, Alg::Ed, "k1", |c| c["exp"] = json!(now() - 240)).await;
    assert_signed_in(&late);
    let too_late = sign_in(&app, &idp, Alg::Ed, "k1", |c| c["exp"] = json!(now() - 600)).await;
    assert_refused(&too_late, StatusCode::UNAUTHORIZED);
}
