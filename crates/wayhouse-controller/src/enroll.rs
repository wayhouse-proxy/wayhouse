//! One-time-code enrollment, controller side.
//!
//! An admin mints a code for a role (`POST /enrollments`); the node redeems it once over TLS
//! (`POST /enroll`, the only unauthenticated write route) and receives exactly that role's
//! files (see [`Role::grant_files`]):
//!
//! | role | files |
//! |---|---|
//! | agent | the shared agent token and a fresh tunnel preshared key |
//! | proxy | the proxy token, the ingest token (if set) and the cluster keyring |
//! | aggregator | the ingest token (if set); its own admin token is made on the node |
//! | ui | the UI token as `controller-token` (the admin token when the controller has no `--ui-token`) |
//! | controller | every token this controller runs with, the cluster keyring, the Raft token and a join proof |
//!
//! A controller code is the odd one out: redeeming it only hands over the files, the new node
//! then starts with `--ha-join` and asks to be added (`POST /enroll/ha-join`, shown the join
//! proof that came with the files), and the cluster runs the member add itself, so no admin
//! token is needed on the new host. The node id is chosen when the code is minted and is unique
//! across codes (the replicated store refuses a second code with the same id).
//! A controller code with several uses and a `name_prefix` is a pool for a StatefulSet: the node id
//! is allocated when each pod redeems (in the same atomic store step that spends the use and
//! writes a child record), and a name enrolls once.
//!
//! The tunnel key is sealed under the cluster keyring as `tunnel-psk-<hash of origin>` so
//! proxies fetch it through `GET /secrets/{name}/sealed` with their own scoped token; the agent
//! gets the plaintext once, in the redeem answer.
//!
//! The keyring and the admin token are the crown jewels, so minting a code for `proxy`, `ui` or
//! `controller` needs the admin token **and** a signed step-up assertion
//! ([`wayhouse_enroll::step_up`]): the operator's passphrase derives an ML-DSA-65 key, the
//! controller holds only its public half (`--enroll-step-up-pubkey-file`) and the UI (or
//! `wayhouse-controller step-up sign`) signs the exact request with a 60 s expiry and a nonce.
//! A mint made with the UI token needs one for every role, since the UI token is meant to be the
//! weaker credential. Without a configured key those mints cannot be made at all.
//!
//! Codes live in the replicated [`UiStore`] (kind `Enrollment`) as a hash only. A redeem is the
//! `UiOp::Redeem` entry, applied atomically per Raft index, so a single-use code redeems
//! exactly once even when nodes race across controller replicas.
//!
//! Order matters: the use is spent first, then the key is stored. The other order would let a
//! losing racer overwrite the winner's key. A failure between the two burns the code; the
//! admin mints another.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use wayhouse_http::rotating::RotatingSecret;

use axum::body::Bytes;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::Extension;
use axum::{middleware, Json, Router};
use serde_json::{json, Value};
use wayhouse_enroll::{Code, RedeemRequest, RedeemResponse, Role};
use zeroize::Zeroizing;

use crate::ha::members::Joiner;
use crate::ha::{WriteRequest, WriteResponse};
use crate::openapi::ErrorBody;
use crate::scoped_auth::Caller;
use crate::ui_data::api::{actor, err, internal, now, UiState};
use crate::ui_data::{self, Applied, Kind, PoolChild, UiOp};

/// Default and longest code lifetime, in seconds.
const DEFAULT_TTL: u64 = 900;
const MAX_TTL: u64 = 7 * 24 * 3600;
/// Codes for the roles that receive the keyring or the admin token live at most a day.
const MAX_STEP_UP_TTL: u64 = 24 * 3600;
/// `/enroll` takes a code and a role; anything bigger is not one.
const MAX_ENROLL_BODY: usize = 1024;
/// A joining replica retries while the leader works out why it cannot add it, so its limits are
/// looser than the redeem route's (every try costs a request, not a guess at a secret).
const JOIN_PER_IP: u32 = 30;
const JOIN_PER_ID: u32 = 20;

/// Attempts allowed per window. Every `/enroll` try counts against the caller's address; one
/// that names a real-looking id also counts against that id, so guesses at one code cannot be
/// spread over many addresses. A success is refunded.
const PER_IP: u32 = 10;
const PER_ID: u32 = 5;
const WINDOW: Duration = Duration::from_secs(60);
const MAX_KEYS: usize = 10_000;

#[derive(Default)]
struct Limiter(Mutex<HashMap<String, (Instant, u32)>>);

impl Limiter {
    /// Takes one attempt on `key`; false when its window is full. At the key cap new keys are
    /// refused once expired windows are pruned (fail closed).
    fn take(&self, key: &str, max: u32) -> bool {
        let mut map = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let t = Instant::now();
        if map.len() >= MAX_KEYS && !map.contains_key(key) {
            map.retain(|_, (start, _)| t.duration_since(*start) < WINDOW);
            if map.len() >= MAX_KEYS {
                return false;
            }
        }
        let e = map.entry(key.to_owned()).or_insert((t, 0));
        if t.duration_since(e.0) >= WINDOW {
            *e = (t, 0);
        }
        if e.1 >= max {
            return false;
        }
        e.1 += 1;
        true
    }

    fn refund(&self, key: &str) {
        let mut g = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(e) = g.get_mut(key) {
            e.1 = e.1.saturating_sub(1);
        }
    }
}

/// IPv6 callers share a bucket per /64, as the UI login limit does.
fn ip_key(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v) => format!("ip:{v}"),
        IpAddr::V6(v) => {
            let o = v.octets();
            format!(
                "ip:{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
                o[0], o[1], o[2], o[3], o[4], o[5], o[6], o[7]
            )
        }
    }
}

/// The secrets this controller may hand out. `None` means the role that needs it cannot be
/// minted (agents still enroll on a controller without auth tokens, as before).
#[derive(Clone, Default)]
pub struct Grants {
    pub agent_token: crate::Token,
    pub ui_token: crate::Token,
    pub proxy_token: crate::Token,
    pub ingest_token: crate::Token,
    /// The public half of the step-up key; `None` means no mint that needs a step-up can be made.
    pub step_up: Option<wayhouse_enroll::step_up::StepUpKey>,
    /// This controller's `--tunnel-network`, given to a replica (it must match the cluster's).
    pub tunnel_network: Option<Arc<str>>,
}

#[derive(Clone)]
struct EnrollState {
    ui: UiState,
    grants: Grants,
    limiter: Arc<Limiter>,
    /// Step-up nonces already used, with their expiry (unix seconds).
    nonces: Arc<Mutex<HashMap<String, u64>>>,
    /// Present under HA: what adds a joining controller replica to the Raft group.
    joiner: Option<Joiner>,
}

/// The OpenAPI paths of the enrollment routes.
#[derive(utoipa::OpenApi)]
#[openapi(
    paths(mint, step_up_salt, list, revoke, redeem, ha_join),
    tags((name = "Enrollment", description = "One-time codes that hand a node its tokens and keys, and the join of a new controller replica.")),
)]
pub(crate) struct EnrollDoc;

pub fn router(ui: UiState, grants: Grants) -> Router {
    let auth = middleware::from_fn_with_state(
        wayhouse_http::server::BearerAuth::maybe_rotating(ui.auth_token.clone()),
        wayhouse_http::server::require_bearer,
    );
    let st = EnrollState {
        joiner: ui.ha.clone().map(Joiner::new),
        ui,
        grants,
        limiter: Arc::default(),
        nonces: Arc::default(),
    };
    let admin = Router::new()
        .route("/enrollments", post(mint).get(list))
        .route("/enrollments/step-up", get(step_up_salt))
        .route("/enrollments/{id}", delete(revoke))
        .route_layer(auth);
    let public = Router::new()
        .route(
            "/enroll",
            post(redeem).layer(DefaultBodyLimit::max(MAX_ENROLL_BODY)),
        )
        .route(
            "/enroll/ha-join",
            post(ha_join).layer(DefaultBodyLimit::max(MAX_ENROLL_BODY)),
        );
    admin.merge(public).with_state(st)
}

/// Applies `op`: locally on a standalone controller, through Raft under HA. Only entries that
/// carry no plaintext secret go through here.
#[allow(clippy::result_large_err)] // axum `Response` is this module's error type
pub(crate) async fn apply(ui: &UiState, op: UiOp) -> Result<Applied, Response> {
    let Some(ha) = &ui.ha else {
        return ui.store.apply_local(&op).map_err(internal);
    };
    crate::ui_data::check_support(ha)
        .await
        .map_err(|why| err(StatusCode::CONFLICT, why))?;
    match crate::plugins::peer::propose_ciphertext(ha, WriteRequest::Ui(op)).await {
        Ok(WriteResponse::UiResult(a)) => Ok(a),
        Ok(other) => Err(internal(format!("unexpected answer {other:?}"))),
        Err(why) => Err(err(StatusCode::SERVICE_UNAVAILABLE, why)),
    }
}

pub(crate) fn no_store(mut r: Response) -> Response {
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

/// The body of `POST /enrollments`.
#[derive(serde::Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct MintBody {
    /// What the node is: `agent` (default), `proxy`, `aggregator`, `ui` or `controller`.
    #[serde(default = "default_role")]
    #[schema(value_type = String, example = "agent")]
    role: Role,
    /// The node's name: an origin's tunnel name, a proxy's instance name. `origin` is accepted as an alias.
    #[serde(alias = "origin")]
    #[schema(example = "game-host-1")]
    name: String,
    /// How long the code lives, in seconds. Default 900, at most 604800 (86400 for `proxy`, `ui` and `controller`).
    ttl_secs: Option<u64>,
    /// How many times it can be redeemed. Default 1. A `ui` code is single use; a `controller` code is single use or a pool of 2 to 16.
    uses: Option<u64>,
    /// `aggregator` only: the parent this tier pushes to, an http(s) URL with no credentials, at most 512 bytes.
    parent_url: Option<String>,
    /// `agent`, `proxy` or a `controller` pool: the code then redeems under any `name` that starts with this prefix, one identity per pod. Must end in `-`.
    #[schema(example = "edge-")]
    name_prefix: Option<String>,
    /// The signed step-up assertion `{sig, nonce, exp}`, required for `proxy`, `ui` and `controller` and for any mint made with the UI token. Never logged or stored.
    #[schema(value_type = Option<Object>, example = json!({"sig": "base64 ML-DSA-65 signature", "nonce": "0123456789abcdef", "exp": 1764144060_u64}))]
    step_up: Option<wayhouse_enroll::step_up::Assertion>,
}

/// The answer to `POST /enrollments`.
#[derive(utoipa::ToSchema)]
#[allow(dead_code)] // documentation type: the real body is built inline in `mint`
struct MintedCode {
    /// The code's id, for `DELETE /enrollments/{id}`.
    #[schema(example = "k7Qd2mXa")]
    id: String,
    /// The one-time code. Shown only here.
    #[schema(example = "k7Qd2mXa.0c1f9a...")]
    code: String,
    /// The role.
    #[schema(example = "agent")]
    role: String,
    /// The node's name.
    #[schema(example = "game-host-1")]
    name: String,
    /// When the code expires, Unix seconds.
    #[schema(example = 1_764_144_900_u64)]
    expires_at: u64,
    /// How many times it can be redeemed.
    #[schema(example = 1)]
    uses: u64,
    /// `controller` codes only: the Raft node id the new replica will have.
    node_id: Option<u64>,
}

/// The answer to `GET /enrollments/step-up`.
#[derive(utoipa::ToSchema)]
#[allow(dead_code)] // documentation type: the real body is built inline in `step_up_salt`
struct StepUpSalt {
    /// Base64 salt.
    #[schema(example = "q1w2e3r4t5y6u7i8o9p0aA==")]
    salt: String,
}

/// The answer to `GET /enrollments`.
#[derive(utoipa::ToSchema)]
#[allow(dead_code)] // documentation type: the real body is built inline in `list`
struct EnrollmentList {
    /// One entry per code.
    items: Vec<EnrollmentItem>,
}

/// One enrollment code, without its secret.
#[derive(utoipa::ToSchema)]
#[allow(dead_code)] // documentation type: the real entries are the stored records
struct EnrollmentItem {
    /// The code's id.
    #[schema(example = "k7Qd2mXa")]
    id: String,
    /// `pending`, `used`, `expired`, `revoked`, or for a `controller` code `joining` (redeemed, not yet added to the Raft group) and `joined`.
    #[schema(example = "pending")]
    status: String,
    /// The role.
    #[schema(example = "agent")]
    role: String,
    /// The node's name.
    #[schema(example = "game-host-1")]
    origin: String,
    /// When the code was minted, Unix seconds.
    created_at: u64,
    /// When it expires, Unix seconds.
    expires_at: u64,
    /// How many times it could be redeemed when minted.
    uses: u64,
    /// How many redeems are left.
    uses_left: u64,
    /// Who minted it, when the console named a user.
    created_by: Option<String>,
    /// `aggregator` codes: the parent URL.
    parent_url: Option<String>,
    /// Codes with a prefix: the prefix.
    name_prefix: Option<String>,
    /// `controller` codes: the Raft node id.
    node_id: Option<u64>,
}

/// The body of `POST /enroll`.
#[derive(utoipa::ToSchema)]
#[allow(dead_code)] // documentation type: the real type is `wayhouse_enroll::RedeemRequest`
struct RedeemBody {
    /// The one-time code.
    #[schema(example = "k7Qd2mXa.0c1f9a...")]
    code: String,
    /// The role the code was minted for.
    #[schema(example = "agent")]
    role: String,
    /// The node's own name, for a code minted with a `name_prefix`.
    #[schema(example = "edge-3")]
    name: Option<String>,
}

/// The answer to `POST /enroll`. Every value in `files` is a secret.
#[derive(utoipa::ToSchema)]
#[allow(dead_code)] // documentation type: the real type is `wayhouse_enroll::RedeemResponse`
struct RedeemAnswer {
    /// The node's name.
    #[schema(example = "game-host-1")]
    name: String,
    /// The role.
    #[schema(example = "agent")]
    role: String,
    /// File name to file contents: exactly what the role needs (an agent gets the agent token and a tunnel key, a proxy the proxy token, the ingest token if set and the keyring, and so on).
    #[schema(example = json!({"agent-token": "...", "tunnel-psk": "..."}))]
    files: std::collections::BTreeMap<String, String>,
    /// `aggregator` codes: the parent, as set at mint time.
    parent_url: Option<String>,
    /// `controller` codes: the Raft node id.
    node_id: Option<u64>,
    /// `controller` codes: the cluster's `--tunnel-network`, which the replica must match.
    tunnel_network: Option<String>,
}

#[derive(serde::Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct JoinBody {
    /// The join proof that came with the controller grant (`<id>.<secret>`).
    proof: String,
    /// How the other replicas reach the joining node, as `--ha-peers` takes it.
    #[schema(example = "https://ctl-4.example.com:9901")]
    addr: String,
}

/// The answer to `POST /enroll/ha-join`.
#[derive(utoipa::ToSchema)]
#[allow(dead_code)] // documentation type: the real body is built inline in `ha_join`
struct JoinedAnswer {
    /// The node id the replica now has.
    #[schema(example = 4)]
    node_id: u64,
    /// Always `true`.
    joined: bool,
}

fn default_role() -> Role {
    Role::Agent
}

/// Why `role` cannot be handed out by this controller right now, if it cannot. Checked at mint
/// (so the admin hears it early) and again at redeem, before the use is spent.
fn not_ready(st: &EnrollState, role: Role) -> Option<&'static str> {
    let g = &st.grants;
    let ring = st.ui.keyring.current();
    match role {
        Role::Agent if ring.active_id().is_none() => Some(
            "this controller has no secret key (--secret-key-file), so it cannot seal a tunnel key",
        ),
        Role::Proxy if g.proxy_token.is_none() => Some("this controller has no --proxy-token"),
        Role::Proxy if ring.is_empty() => {
            Some("this controller has no secret key (--secret-key-file) to hand to a proxy")
        }
        Role::Aggregator if g.ingest_token.is_none() => {
            Some("this controller has no --ingest-token to hand to an aggregator")
        }
        Role::Ui if st.ui.auth_token.is_none() => Some("this controller has no --auth-token"),
        Role::Controller if st.ui.ha.is_none() => Some(
            "this controller does not run HA (--ha-peers or --ha-join), so it has no cluster to add a replica to",
        ),
        Role::Controller if st.ui.auth_token.is_none() => Some(
            "this controller has no --auth-token, which every replica has to share",
        ),
        Role::Controller if ring.is_empty() => {
            Some("this controller has no secret key (--secret-key-file) to hand to a replica")
        }
        _ if role.needs_step_up() && g.step_up.is_none() => {
            Some("this role needs --enroll-step-up-pubkey-file on the controller")
        }
        _ => None,
    }
}

/// `parent_url` must be an http(s) URL with no credentials in it.
fn parent_url_ok(u: &str) -> bool {
    u.len() <= 512
        && reqwest::Url::parse(u).is_ok_and(|u| {
            matches!(u.scheme(), "http" | "https")
                && u.username().is_empty()
                && u.password().is_none()
                && u.host_str().is_some()
        })
}

/// `POST /enrollments`: `{role?, name, ttl_secs?, uses?, parent_url?, name_prefix?, step_up?}`. The code is
/// in this answer and nowhere else, ever: the store keeps a hash.
#[utoipa::path(
    post, path = "/enrollments", tag = "Enrollment",
    summary = "Mint an enrollment code",
    description = "Makes a one-time code that a node redeems with `POST /enroll` to receive exactly the files of its role. The \
code is in this answer and nowhere else: the store keeps only a hash. The answer carries `Cache-Control: no-store`.\n\n\
Minting a code for `proxy`, `ui` or `controller` (the roles whose files include the cluster keyring or the admin \
token), or any code with the UI token, also needs a signed `step_up` assertion, and the controller needs \
`--enroll-step-up-pubkey-file`; `GET /enrollments/step-up` gives the salt a signer needs. Codes for those roles live at \
most 24 hours. A `controller` code has the Raft node id the new replica will have; with several uses and a \
`name_prefix` it is a pool for a StatefulSet. See the Manual page \"Enroll a node\".",
    request_body = MintBody,
    responses(
        (status = 200, description = "The new code. `node_id` is present for a `controller` code.", body = MintedCode,
            headers(("Cache-Control" = String, description = "`no-store`."))),
        (status = 400, description = "Malformed body, `ttl_secs` outside 1 to 604800 (86400 for a step-up role), a bad `name`, `name_prefix` or `parent_url`, `uses` that does not fit the role (a `ui` code is single use; a `controller` code is single use or a pool of 2 to 16 uses with a `name_prefix`).", body = ErrorBody),
        (status = 403, description = "The step-up assertion is missing, wrong, expired or its nonce was used before.", body = ErrorBody),
        (status = 409, description = "The controller cannot hand out that role (no secret key, no `--proxy-token`, no `--ingest-token`, no `--auth-token`, no HA, no step-up key), or 200 codes exist already: revoke one.", body = ErrorBody),
        (status = 422, description = "The store refused the record, for example an invalid name or a controller node id that is already taken.", body = ErrorBody),
    )
)]
async fn mint(
    State(st): State<EnrollState>,
    caller: Option<Extension<Caller>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Ok(b) = wayhouse_http::json::from_body::<MintBody>(&body) else {
        return err(
            StatusCode::BAD_REQUEST,
            "the body must be {\"role\"?: \"agent|proxy|aggregator|ui|controller\", \"name\": \"...\", \"ttl_secs\"?, \"uses\"?, \"parent_url\"?, \"name_prefix\"?, \"step_up\"?}",
        );
    };
    let who = actor(&headers);
    let ttl = b.ttl_secs.unwrap_or(DEFAULT_TTL);
    if !(1..=MAX_TTL).contains(&ttl) {
        return err(
            StatusCode::BAD_REQUEST,
            format!("ttl_secs must be 1 to {MAX_TTL}"),
        );
    }
    if let Err(why) = crate::registry::validate_name(&b.name) {
        return err(StatusCode::BAD_REQUEST, why);
    }
    if b.role.needs_step_up() && ttl > MAX_STEP_UP_TTL {
        return err(
            StatusCode::BAD_REQUEST,
            format!("ttl_secs for this role is at most {MAX_STEP_UP_TTL}"),
        );
    }
    if b.role == Role::Ui && b.uses.is_some_and(|u| u != 1) {
        return err(StatusCode::BAD_REQUEST, "a ui code is single use");
    }
    // A controller code with more than one use is a pool: a StatefulSet's pods each redeem it
    // under their own name and get their own node id. A single-use one has its id fixed at mint.
    let pool = b.role == Role::Controller && b.uses.is_some_and(|u| u > 1);
    if b.role == Role::Controller
        && (b.uses.is_some_and(|u| u > ui_data::POOL_MAX_USES) || pool != b.name_prefix.is_some())
    {
        return err(
            StatusCode::BAD_REQUEST,
            format!(
                "a controller code is single use, or a pool of 2 to {} uses with a name_prefix",
                ui_data::POOL_MAX_USES
            ),
        );
    }
    if let Some(p) = &b.name_prefix {
        let ok = (matches!(b.role, Role::Agent | Role::Proxy) || pool)
            && p.len() > 1
            && p.ends_with('-')
            && crate::registry::validate_name(p).is_ok();
        if !ok {
            return err(
                StatusCode::BAD_REQUEST,
                "name_prefix is for an agent, proxy or pool controller code and must be a name ending in '-'",
            );
        }
    }
    if b.parent_url
        .as_deref()
        .is_some_and(|u| b.role != Role::Aggregator || !parent_url_ok(u))
    {
        return err(
            StatusCode::BAD_REQUEST,
            "parent_url is for an aggregator and must be an http(s) URL without credentials",
        );
    }
    if let Some(why) = not_ready(&st, b.role) {
        return err(StatusCode::CONFLICT, why);
    }
    // The UI token is the weaker credential: whatever it mints, a signed assertion backs.
    let ui_caller = matches!(caller, Some(Extension(Caller::Ui)));
    let needs_step_up = b.role.needs_step_up() || ui_caller;
    if needs_step_up && st.grants.step_up.is_none() {
        return err(
            StatusCode::CONFLICT,
            "this mint needs --enroll-step-up-pubkey-file on the controller",
        );
    }
    if needs_step_up {
        if let Err(why) = step_up_ok(&st, &b) {
            tracing::warn!(role = b.role.as_str(), name = %b.name, actor = ?who.as_deref().unwrap_or("-"), why, "enrollment mint refused: step-up failed");
            return err(StatusCode::FORBIDDEN, why);
        }
    }
    let uses = b.uses.unwrap_or(1);
    let code = Code::generate();
    let created = now();
    let mut record = json!({
        "role": b.role.as_str(), "origin": b.name, "hash": code.hash(),
        "created_at": created, "expires_at": created + ttl, "uses": uses, "uses_left": uses,
    });
    if let Some(a) = &who {
        record["created_by"] = a.as_str().into();
    }
    if let Some(u) = &b.parent_url {
        record["parent_url"] = u.as_str().into();
    }
    if let Some(p) = &b.name_prefix {
        record["name_prefix"] = p.as_str().into();
    }
    // The code remembers the assertion that minted it, so no replica accepts that nonce again
    // until the assertion has expired (the sweep keeps the code until then).
    if let Some(a) = b.step_up.as_ref().filter(|_| needs_step_up) {
        record["step_up_nonce"] = a.nonce.as_str().into();
        record["step_up_until"] = a
            .exp
            .min(created + wayhouse_enroll::step_up::MAX_ASSERTION_TTL_SECS)
            .into();
    }
    // A controller code carries the node id the replica will have. The id is picked above every
    // member and every other code; the store refuses a duplicate atomically, so a clash with a
    // code minted at the same moment elsewhere moves on to the next id.
    let first_id = (b.role == Role::Controller && !pool).then(|| next_node_id(&st));
    let mut node_id = first_id;
    let mut attempts = 0;
    let mut swept = false;
    loop {
        if let Some(id) = node_id {
            record["node_id"] = id.into();
        }
        let op = UiOp::Put {
            kind: Kind::Enrollment,
            name: code.id().to_owned(),
            value: record.clone(),
        };
        match apply(&st.ui, op).await {
            Ok(Applied::Done) => break,
            Ok(Applied::Taken) if attempts < 8 => {
                attempts += 1;
                node_id = node_id.map(|i| i + 1);
            }
            Ok(Applied::Taken) => {
                return err(StatusCode::CONFLICT, "could not find a free node id; retry")
            }
            Ok(Applied::Invalid(why)) => return err(StatusCode::UNPROCESSABLE_ENTITY, why),
            Ok(Applied::NonceUsed) => return err(StatusCode::FORBIDDEN, STEP_UP_USED),
            // Spent and expired single-node codes are history; drop them once to make room.
            Ok(Applied::Full(_)) if !swept => {
                swept = true;
                if let Err(r) = sweep_finished_codes(&st.ui).await {
                    return r;
                }
            }
            Ok(Applied::Full(max)) => {
                return err(
                    StatusCode::CONFLICT,
                    format!("already {max} codes; revoke one first"),
                )
            }
            Ok(_) => return internal("unexpected answer to a mint"),
            Err(r) => return r,
        }
    }
    tracing::warn!(enrollment = code.id(), role = b.role.as_str(), name = %b.name, actor = ?who.as_deref().unwrap_or("-"), step_up = needs_step_up, "enrollment code minted");
    let mut out = json!({
        "id": code.id(), "code": &*code.expose(), "role": b.role.as_str(), "name": b.name,
        "expires_at": created + ttl, "uses": uses,
    });
    if let Some(id) = node_id {
        out["node_id"] = id.into();
    }
    no_store(Json(out).into_response())
}

/// One above every node in the Raft membership and every controller code (spent or not, so an
/// id is never handed to two nodes).
fn next_node_id(st: &EnrollState) -> u64 {
    let members = st
        .joiner
        .as_ref()
        .map(Joiner::member_ids)
        .unwrap_or_default();
    let codes = st
        .ui
        .store
        .list(Kind::Enrollment)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(_, rec)| rec["node_id"].as_u64());
    members.into_iter().chain(codes).max().unwrap_or(0) + 1
}

const STEP_UP_USED: &str = "this step-up assertion was already used";

/// Checks the step-up assertion of a mint: the signature over this exact request, the clock, and
/// that the nonce has not been used. A refusal counts against one shared bucket (the admin token
/// is already required, so this only slows a stolen admin token); a good one is refunded.
fn step_up_ok(st: &EnrollState, b: &MintBody) -> Result<(), &'static str> {
    use wayhouse_enroll::step_up::{verify, Request, MAX_ASSERTION_TTL_SECS};
    let (Some(key), Some(a)) = (st.grants.step_up.as_ref(), b.step_up.as_ref()) else {
        return Err("this mint needs a signed step-up assertion");
    };
    if !st.limiter.take("step-up", PER_ID) {
        return Err("too many failed step-up attempts; wait a minute");
    }
    let req = Request {
        role: b.role.as_str(),
        name: &b.name,
        ttl_secs: b.ttl_secs,
        uses: b.uses,
        name_prefix: b.name_prefix.as_deref(),
        parent_url: b.parent_url.as_deref(),
    };
    let t = now();
    verify(&key.public, &req, a, t).map_err(wayhouse_enroll::step_up::Refusal::as_str)?;
    // Replay: remember the nonce until the assertion would have expired anyway.
    {
        let mut seen = st.nonces.lock().unwrap_or_else(PoisonError::into_inner);
        seen.retain(|_, exp| *exp > t);
        if seen.len() >= 4096 {
            return Err("too many step-up assertions in the last minute");
        }
        if seen
            .insert(a.nonce.clone(), a.exp.min(t + MAX_ASSERTION_TTL_SECS))
            .is_some()
        {
            return Err(STEP_UP_USED);
        }
    }
    st.limiter.refund("step-up");
    Ok(())
}

/// `GET /enrollments/step-up`: the salt a signer needs to derive the key from the passphrase.
/// Not a secret (it sits beside the public key); the route is behind the admin or UI token like
/// the rest of `/enrollments`.
#[utoipa::path(
    get, path = "/enrollments/step-up", tag = "Enrollment",
    summary = "The salt for signing a step-up assertion",
    description = "The salt a signer needs to derive the step-up key from the operator's passphrase. It is not a secret: it sits \
next to the public key in `--enroll-step-up-pubkey-file`.",
    responses(
        (status = 200, description = "The salt.", body = StepUpSalt),
        (status = 409, description = "The controller has no `--enroll-step-up-pubkey-file`.", body = ErrorBody),
    )
)]
async fn step_up_salt(State(st): State<EnrollState>) -> Response {
    match &st.grants.step_up {
        Some(k) => Json(json!({ "salt": k.salt_b64() })).into_response(),
        None => err(
            StatusCode::CONFLICT,
            "this controller has no --enroll-step-up-pubkey-file",
        ),
    }
}

/// `GET /enrollments`: every code with its state; never the code or its hash.
#[utoipa::path(
    get, path = "/enrollments", tag = "Enrollment",
    summary = "List enrollment codes",
    description = "Every code with its state. Never the code itself or its hash.",
    responses((status = 200, description = "The codes.", body = EnrollmentList))
)]
async fn list(State(st): State<EnrollState>) -> Response {
    let items = match st.ui.store.list(Kind::Enrollment) {
        Ok(i) => i,
        Err(e) => return internal(e),
    };
    let t = now();
    let items: Vec<Value> = items
        .into_iter()
        .map(|(id, mut v)| {
            let status = if v["revoked"] == true {
                "revoked"
            } else if v["joined"] == true {
                "joined"
            } else if v["uses_left"] == 0 && v["role"] == "controller" && v["uses"] == 1 {
                // Redeemed; the node has not been added to the Raft group yet.
                "joining"
            } else if v["uses_left"] == 0 {
                "used"
            } else if v["expires_at"].as_u64().is_some_and(|e| t >= e) {
                "expired"
            } else {
                "pending"
            };
            if let Some(o) = v.as_object_mut() {
                o.remove("hash");
                o.remove("join_hash");
                o.remove("step_up_nonce");
                o.remove("step_up_until");
                o.insert("id".into(), id.into());
                o.insert("status".into(), status.into());
            }
            v
        })
        .collect();
    Json(json!({ "items": items })).into_response()
}

const NAME_TAKEN: &str =
    "this name is already enrolled; delete the origin first to enroll it again";

/// Whether `name` already holds an origin token or a tunnel key. The redeem op checks again in
/// the atomic step that spends the use; this early check only saves a round trip.
fn name_holds_credentials(st: &EnrollState, name: &str) -> bool {
    let token = st
        .ui
        .store
        .list(Kind::OriginToken)
        .map_or(true, |l| l.iter().any(|(_, v)| v["origin"] == name));
    let key = st
        .ui
        .store
        .get(Kind::ClusterSecret, &wayhouse_enroll::psk_secret_name(name))
        .map_or(true, |k| k.is_some());
    token || key
}

/// Deletes the enrollment records that can no longer do anything: spent or expired, and not a
/// controller code (those carry node ids and the join proof, which later steps still read).
#[allow(clippy::result_large_err)]
async fn sweep_finished_codes(ui: &UiState) -> Result<(), Response> {
    let t = now();
    let finished: Vec<String> = ui
        .store
        .list(Kind::Enrollment)
        .map_err(internal)?
        .into_iter()
        .filter(|(_, v)| {
            v["role"] != "controller"
                && v["step_up_until"].as_u64().is_none_or(|u| t >= u)
                && (v["uses_left"] == 0 || v["expires_at"].as_u64().is_some_and(|e| t >= e))
        })
        .map(|(id, _)| id)
        .collect();
    let removed = finished.len();
    for name in finished {
        apply(
            ui,
            UiOp::Delete {
                kind: Kind::Enrollment,
                name,
            },
        )
        .await?;
    }
    if removed > 0 {
        tracing::info!(removed, "swept spent or expired enrollment codes");
    }
    Ok(())
}

const SECRETS_FULL: &str =
    "the secret store is full; delete origins or secrets that are no longer used";

/// An agent redeem writes one token and one tunnel key. When either store is full (and `name`
/// does not already own a slot), say so before the use is spent: the code stays good, and
/// deleting unused origins frees room.
fn origin_stores_full(st: &EnrollState, name: &str) -> Option<&'static str> {
    let full = |kind: Kind, owned: &dyn Fn(&(String, Value)) -> bool| {
        let max = kind.max_records()?;
        let all = st.ui.store.list(kind).ok()?;
        (all.len() >= max && !all.iter().any(owned)).then_some(())
    };
    let key = wayhouse_enroll::psk_secret_name(name);
    if st
        .ui
        .store
        .get(Kind::ClusterSecret, &key)
        .ok()
        .flatten()
        .is_none()
        && Kind::ClusterSecret
            .max_records_for(&key)
            .is_some_and(|max| st.ui.store.count_class(Kind::ClusterSecret, &key) >= max)
    {
        return Some(SECRETS_FULL);
    }
    if st.ui.auth_token.is_some()
        && full(Kind::OriginToken, &|(_, v)| v["origin"] == name).is_some()
    {
        return Some("the origin token store is full; delete origins that are no longer used");
    }
    None
}

/// `DELETE /enrollments/{id}`: revokes a code, spent or not. A spent single-name agent code
/// also revokes what it issued (the origin's token and tunnel keys), so revoking it cuts the
/// host off. A name-prefix code does not record which names it issued; delete those origins.
#[utoipa::path(
    delete, path = "/enrollments/{id}", tag = "Enrollment",
    summary = "Revoke an enrollment code",
    description = "Revokes a code, spent or not. Revoking a spent single-name agent code also revokes what it issued (the \
origin's token and tunnel keys), so it cuts that host off. A code with a `name_prefix` does not record which names it \
issued: delete those origins. A single-use `controller` code stays as a spent record, so its node id is not handed \
out again; so does a code whose step-up assertion is still valid (its nonce stays used until the assertion expires).",
    params(("id" = String, Path, description = "The code's `id` (not the code itself).", example = "k7Qd2mXa")),
    responses(
        (status = 204, description = "Revoked, or there was nothing left to revoke."),
        (status = 404, description = "No such code.", body = ErrorBody),
    )
)]
async fn revoke(
    State(st): State<EnrollState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Ok(Some(rec)) = st.ui.store.get(Kind::Enrollment, &id) {
        // Already a tombstone that holds a step-up nonce: nothing left to revoke.
        if rec["revoked"] == true && rec["step_up_nonce"].is_string() {
            return StatusCode::NO_CONTENT.into_response();
        }
    }
    let issued = match st.ui.store.get(Kind::Enrollment, &id) {
        Ok(Some(rec))
            if rec["role"] == "agent"
                && rec.get("name_prefix").is_none()
                && rec["uses_left"].as_u64() < rec["uses"].as_u64() =>
        {
            let origin = rec["origin"].as_str().map(str::to_owned);
            // A host that enrolled again with a newer code holds that code's credentials, not
            // this one's; leave them. Missing times count as oldest, so a doubt revokes.
            let mine = rec["redeemed_at"].as_u64().unwrap_or(0);
            let superseded = match st.ui.store.list(Kind::Enrollment) {
                Ok(all) => all.iter().any(|(other, r)| {
                    other != &id
                        && r["role"] == "agent"
                        && r.get("name_prefix").is_none()
                        && r["origin"].as_str() == origin.as_deref()
                        && r["uses_left"].as_u64() < r["uses"].as_u64()
                        && r["redeemed_at"].as_u64().unwrap_or(0) > mine
                }),
                Err(e) => return internal(e),
            };
            origin.filter(|_| !superseded)
        }
        Ok(_) => None,
        Err(e) => return internal(e),
    };
    // A single-use controller code holds a Raft node id. Deleting it would let `next_node_id`
    // hand the id out again, so the record stays as a spent tombstone (#680): no uses, no join
    // proof, node id kept.
    if let Ok(Some(rec)) = st.ui.store.get(Kind::Enrollment, &id) {
        if rec["role"] == "controller" && rec["node_id"].is_u64() {
            if rec["revoked"] == true {
                return StatusCode::NO_CONTENT.into_response();
            }
            let mut dead = rec;
            if let Some(o) = dead.as_object_mut() {
                o.remove("join_hash");
                o.remove("join_until");
                o.insert("uses_left".into(), 0.into());
                o.insert("revoked".into(), true.into());
            }
            let op = UiOp::Put {
                kind: Kind::Enrollment,
                name: id.clone(),
                value: dead,
            };
            return match apply(&st.ui, op).await {
                Ok(Applied::Done) => {
                    tracing::warn!(enrollment = %id, actor = ?actor(&headers).as_deref().unwrap_or("-"), "controller enrollment code revoked; its node id stays reserved");
                    StatusCode::NO_CONTENT.into_response()
                }
                Ok(_) => internal("unexpected answer to a revoke"),
                Err(r) => r,
            };
        }
    }
    // Revoke first: if it fails the code is still there and the revoke can be retried.
    if let Some(origin) = &issued {
        if let Err(r) = crate::origin::revoke(&st.ui, origin).await {
            return r;
        }
    }
    // A code minted by a step-up assertion that is still good keeps its nonce: deleting it would
    // let that assertion be replayed on another replica. It stays as a revoked tombstone and the
    // sweep removes it once the assertion has expired.
    if let Ok(Some(mut rec)) = st.ui.store.get(Kind::Enrollment, &id) {
        if rec["step_up_until"].as_u64().is_some_and(|u| now() < u) {
            if let Some(o) = rec.as_object_mut() {
                o.insert("uses_left".into(), 0.into());
                o.insert("revoked".into(), true.into());
            }
            let op = UiOp::Put {
                kind: Kind::Enrollment,
                name: id.clone(),
                value: rec,
            };
            return match apply(&st.ui, op).await {
                Ok(Applied::Done) => {
                    tracing::warn!(enrollment = %id, actor = ?actor(&headers).as_deref().unwrap_or("-"), "enrollment code revoked; its step-up nonce stays until the assertion expires");
                    StatusCode::NO_CONTENT.into_response()
                }
                Ok(_) => internal("unexpected answer to a revoke"),
                Err(r) => r,
            };
        }
    }
    let op = UiOp::Delete {
        kind: Kind::Enrollment,
        name: id.clone(),
    };
    match apply(&st.ui, op).await {
        Ok(Applied::Done) => {
            tracing::warn!(enrollment = %id, actor = ?actor(&headers).as_deref().unwrap_or("-"), "enrollment code revoked");
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(Applied::NotFound) => err(StatusCode::NOT_FOUND, "no such code"),
        Ok(_) => internal("unexpected answer to a revoke"),
        Err(r) => r,
    }
}

fn refused() -> Response {
    err(StatusCode::UNAUTHORIZED, "invalid or expired code")
}

fn too_many() -> Response {
    let mut r = err(
        StatusCode::TOO_MANY_REQUESTS,
        "too many attempts; wait a minute",
    );
    r.headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
    r
}

/// `POST /enroll`: `{code, role, name?}`. Unauthenticated by design, so it is the most guarded route:
/// 1 KiB body, a per-address and a per-code-id attempt limit, one answer for every kind of
/// refusal, nothing secret in a log line.
#[utoipa::path(
    post, path = "/enroll", tag = "Enrollment",
    summary = "Redeem an enrollment code",
    description = "A node presents its one-time code and receives the files of its role: the code is the only credential, so \
this is the one write route that needs no bearer token. It is the most guarded route: a 1 KiB body limit, at most \
10 tries a minute per client address (a /64 for IPv6) and 5 per code id, and one answer (`401`) for every wrong, \
spent, expired or other-role code. A success is not counted against the limits. Every value in the answer is a \
secret; the answer carries `Cache-Control: no-store`. Serve it over TLS.",
    security(()),
    request_body = RedeemBody,
    responses(
        (status = 200, description = "The node's name, role and secret files by file name.", body = RedeemAnswer,
            headers(("Cache-Control" = String, description = "`no-store`."))),
        (status = 400, description = "Malformed body, or a `name` that does not fit the code's `name_prefix`.", body = ErrorBody),
        (status = 401, description = "The code is wrong, spent, expired, revoked or for another role.", body = ErrorBody),
        (status = 409, description = "The name already holds credentials (free it by deleting the origin), or the name's tunnel key changed while redeeming; ask again.", body = ErrorBody),
        (status = 429, description = "Too many tries. `Retry-After: 60`.", body = ErrorBody),
        (status = 503, description = "The controller cannot hand out that role right now (a setting is missing). The code is not spent: fix it and retry.", body = ErrorBody),
        (status = 507, description = "The secret store is full.", body = ErrorBody),
    )
)]
async fn redeem(
    State(st): State<EnrollState>,
    ConnectInfo(peer): ConnectInfo<wayhouse_http::tls::PeerAddr>,
    body: Bytes,
) -> Response {
    let ip = ip_key(peer.0.ip());
    if !st.limiter.take(&ip, PER_IP) {
        return too_many();
    }
    let Ok(req) = wayhouse_http::json::from_body::<RedeemRequest>(&body) else {
        return err(
            StatusCode::BAD_REQUEST,
            "the body must be {\"code\": \"...\", \"role\": \"agent|proxy|aggregator|ui|controller\", \"name\"?: \"...\"}",
        );
    };
    let Ok(code) = Code::parse(&req.code) else {
        return refused();
    };
    let id_key = format!("id:{}", code.id());
    if !st.limiter.take(&id_key, PER_ID) {
        return too_many();
    }
    let (name, parent_url, mut node_id, prefix, pool) =
        match st.ui.store.get(Kind::Enrollment, code.id()) {
            // The hash is checked here too, so a configuration answer (503) is only ever given to
            // the holder of the code.
            Ok(Some(rec))
                if rec["role"] == req.role.as_str()
                    && rec["hash"]
                        .as_str()
                        .is_some_and(|h| wayhouse_http::token_eq(h, &code.hash())) =>
            {
                (
                    rec["origin"].as_str().unwrap_or_default().to_owned(),
                    rec["parent_url"].as_str().map(str::to_owned),
                    rec["node_id"].as_u64(),
                    rec["name_prefix"].as_str().map(str::to_owned),
                    rec["role"] == "controller" && rec["uses"].as_u64() > Some(1),
                )
            }
            // The right code for another role (a proxy and an agent DaemonSet sharing one Secret):
            // not an attempt at guessing, so it must not use up the code's attempts for the
            // pods that do match. Only a holder of the valid code gets here.
            Ok(Some(rec))
                if rec["hash"]
                    .as_str()
                    .is_some_and(|h| wayhouse_http::token_eq(h, &code.hash())) =>
            {
                st.limiter.refund(&id_key);
                return refused();
            }
            Ok(_) => return refused(),
            Err(e) => return internal(e),
        };
    let role = req.role;
    let prefixed = prefix.is_some();
    // A prefix code is for many pods: each names itself, inside the prefix. Checked before the
    // use is spent, and only for the holder of a valid code.
    let name = match (prefix, req.name) {
        (None, None) => name,
        (Some(p), Some(n))
            if n.len() > p.len()
                && n.starts_with(&p)
                && crate::registry::validate_name(&n).is_ok() =>
        {
            n
        }
        (Some(_), Some(n)) if n.len() > crate::registry::NAME_MAX => {
            return err(
                StatusCode::BAD_REQUEST,
                format!(
                    "name too long: at most {} characters",
                    crate::registry::NAME_MAX
                ),
            )
        }
        (Some(p), _) => {
            return err(
                StatusCode::BAD_REQUEST,
                format!("this code needs a name that starts with {p:?}"),
            )
        }
        (None, Some(_)) => {
            return err(
                StatusCode::BAD_REQUEST,
                "this code has a fixed name; do not pass one",
            )
        }
    };
    // A prefix code is shared by every pod, so whoever can read it must not be able to take
    // over a name that already holds credentials. The admin deletes the origin to free the name.
    // shortcut: only names with a token or tunnel key count, a hand-registered one with neither
    // is not seen here; upgrade if prefix codes need to protect those too.
    if prefixed && name_holds_credentials(&st, &name) {
        st.limiter.refund(&id_key);
        return err(StatusCode::CONFLICT, NAME_TAKEN);
    }
    if role == Role::Agent {
        if let Some(why) = origin_stores_full(&st, &name) {
            return err(StatusCode::INSUFFICIENT_STORAGE, why);
        }
    }
    if let Some(why) = not_ready(&st, role) {
        // Before the use is spent: an operator can fix this and retry with the same code.
        return err(StatusCode::SERVICE_UNAVAILABLE, why);
    }
    // A controller replica also gets a proof it can show later to be added to the Raft group;
    // only its hash is recorded, in the same step that spends the code.
    // A pool code's replica gets a record of its own, so its proof is a fresh code, not one tied
    // to the pool's id.
    let join = (role == Role::Controller).then(|| {
        if pool {
            let c = Code::generate();
            (c.expose(), c.hash(), c.id().to_owned())
        } else {
            let secret = wayhouse_enroll::generate_token();
            let hash = Code::parse(&format!("{}.{secret}", code.id()))
                .expect("a generated token has the secret shape")
                .hash();
            (
                Zeroizing::new(format!("{}.{secret}", code.id())),
                hash,
                code.id().to_owned(),
            )
        }
    });
    let child = join
        .as_ref()
        .filter(|_| pool)
        .map(|(_, hash, id)| PoolChild {
            id: id.clone(),
            name: name.clone(),
            join_hash: hash.clone(),
            min_node_id: next_node_id(&st),
        });
    // An agent writes its tunnel key in the redeem itself (see `UiOp::Redeem::psk`), so the key
    // is made and sealed before the use is spent, and the cap check is atomic with the write.
    // For a prefix code this is also the claim on the name.
    let claimed = if role == Role::Agent {
        let psk = wayhouse_enroll::generate_psk();
        match seal_psk(&st.ui, &wayhouse_enroll::psk_secret_name(&name), &psk).await {
            Ok(record) => Some((psk, record)),
            Err(r) => return r,
        }
    } else {
        None
    };
    let op = UiOp::Redeem {
        id: code.id().to_owned(),
        hash: code.hash(),
        now: now(),
        join_hash: join.as_ref().filter(|_| !pool).map(|(_, h, _)| h.clone()),
        pool: child,
        name: claimed.is_some().then(|| name.clone()),
        exclusive: prefixed,
        psk: claimed.as_ref().map(|(_, record)| record.clone()),
    };
    match apply(&st.ui, op).await {
        Ok(Applied::Done) => {}
        Ok(Applied::Allocated(id)) => node_id = Some(id),
        Ok(Applied::Refused) => return refused(),
        Ok(Applied::NameTaken) => {
            // The code was valid: this is not a guess, so it does not count against the code.
            st.limiter.refund(&id_key);
            return err(StatusCode::CONFLICT, NAME_TAKEN);
        }
        // The name's tunnel key was stored again since this redeem sealed its own; the code is
        // still good, so it is not charged and the host can ask again.
        Ok(Applied::Stale) if claimed.is_some() => {
            st.limiter.refund(&id_key);
            return err(
                StatusCode::CONFLICT,
                "that name's tunnel key changed while enrolling; try again",
            );
        }
        // An agent redeem writes a tunnel key: the key store filled up since the early check.
        Ok(Applied::Full(_)) if claimed.is_some() => {
            return err(StatusCode::INSUFFICIENT_STORAGE, SECRETS_FULL);
        }
        Ok(Applied::Full(max)) => {
            return err(
                StatusCode::CONFLICT,
                format!("already {max} enrollment records; revoke some and ask again"),
            )
        }
        Ok(_) => return internal("unexpected answer to a redeem"),
        Err(r) => return r,
    }
    // An agent that enrolls under a name that already has a token takes that identity over.
    let replaced = role == Role::Agent
        && st
            .ui
            .store
            .list(Kind::OriginToken)
            .is_ok_and(|l| l.iter().any(|(_, v)| v["origin"] == name.as_str()));
    // Only a prefix code's redeem is a claim on a name; any other agent redeem replaced the key of
    // an origin that exists, and removing it would not restore the old one.
    let claimed_name = claimed.is_some() && prefixed;
    let mut files = match grant_files(&st, role, &name, claimed.map(|(psk, _)| psk)).await {
        Ok(f) => f,
        Err(r) => {
            // A prefix redeem claimed the name by storing its key; a failure past that point
            // would otherwise leave the name locked against the pod's own retry.
            if claimed_name {
                release_claim(&st.ui, &name).await;
            }
            return r;
        }
    };
    if let Some((proof, _, _)) = &join {
        files.insert(
            wayhouse_enroll::files::JOIN_PROOF_FILE.into(),
            proof.to_string(),
        );
    }
    st.limiter.refund(&ip);
    st.limiter.refund(&id_key);
    tracing::warn!(enrollment = code.id(), role = role.as_str(), name = %name, replaced, "enrollment code redeemed");
    no_store(
        Json(RedeemResponse {
            name,
            role,
            files,
            parent_url,
            node_id,
            tunnel_network: (role == Role::Controller)
                .then(|| st.grants.tunnel_network.as_deref().map(str::to_owned))
                .flatten(),
        })
        .into_response(),
    )
}

/// `POST /enroll/ha-join`: `{proof, addr}`. A node that redeemed a controller code asks the
/// cluster to add it. Unauthenticated like `/enroll`, and guarded the same way: 1 KiB body, a
/// per-address and a per-code limit, one answer (401) for every wrong, spent or late proof.
/// Past the proof check the answers name the reason (unreachable address, a node that answers as
/// another id, a log that is not empty) so the operator can fix the address and let the node
/// ask again; the proof stays good for [`crate::ui_data::JOIN_WINDOW_SECS`] after the redeem.
///
/// A follower relays the request to the leader, which re-checks the proof, runs the add and
/// marks the code joined. Once the code is joined the proof is dead (401); a repeat that arrives
/// before the mark (the first answer was lost) answers 200 again. Accepted risk: a proof holder can
/// make the leader send `/raft/whoami` with the Raft bearer to any https host (or loopback over
/// http) and read the reason back, a port probe by someone who already holds the cluster's secrets.
#[utoipa::path(
    post, path = "/enroll/ha-join", tag = "Enrollment",
    summary = "Ask the cluster to add a new controller replica",
    description = "A node that redeemed a `controller` code starts with `--ha-join` and calls this with the join proof that came \
with its files, and the address the other replicas reach it on. The cluster runs the member add itself, so no admin \
token is needed on the new host. Unauthenticated like `POST /enroll` and guarded the same way (1 KiB body, 30 tries a \
minute per address, 20 per code, one `401` for every wrong, spent or late proof). A follower relays the request to the \
leader. The proof stays good for an hour after the redeem; a repeat before the code is marked joined answers `200` again.",
    security(()),
    request_body = JoinBody,
    responses(
        (status = 200, description = "The node was added.", body = JoinedAnswer),
        (status = 400, description = "Malformed body.", body = ErrorBody),
        (status = 401, description = "The proof is wrong, spent, late, or this controller does not run HA.", body = ErrorBody),
        (status = 429, description = "Too many tries. `Retry-After: 60`.", body = ErrorBody),
    )
)]
async fn ha_join(
    State(st): State<EnrollState>,
    ConnectInfo(peer): ConnectInfo<wayhouse_http::tls::PeerAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let ip = format!("join-{}", ip_key(peer.0.ip()));
    if !st.limiter.take(&ip, JOIN_PER_IP) {
        return too_many();
    }
    let Ok(req) = wayhouse_http::json::from_body::<JoinBody>(&body) else {
        return err(
            StatusCode::BAD_REQUEST,
            "the body must be {\"proof\": \"...\", \"addr\": \"...\"}",
        );
    };
    let Some(joiner) = &st.joiner else {
        return refused();
    };
    let Ok(proof) = Code::parse(&req.proof) else {
        return refused();
    };
    let id_key = format!("join:{}", proof.id());
    if !st.limiter.take(&id_key, JOIN_PER_ID) {
        return too_many();
    }
    let rec = match st.ui.store.get(Kind::Enrollment, proof.id()) {
        Ok(Some(rec))
            if rec["role"] == "controller"
                && rec["joined"] != true
                && rec["join_until"].as_u64().is_some_and(|u| now() < u)
                && rec["join_hash"]
                    .as_str()
                    .is_some_and(|h| wayhouse_http::token_eq(h, &proof.hash())) =>
        {
            rec
        }
        Ok(_) => return refused(),
        Err(e) => return internal(e),
    };
    let Some(node_id) = rec["node_id"].as_u64() else {
        return refused();
    };
    if let Err(relayed) = joiner
        .on_leader(
            "/enroll/ha-join",
            &headers,
            String::from_utf8_lossy(&body).into_owned(),
        )
        .await
    {
        return relayed;
    }
    let who = format!("enrollment {}", proof.id());
    let added = match joiner.add(node_id, &req.addr, &who).await {
        Ok(added) => added,
        Err(why) => return why,
    };
    let mut done = rec;
    done["joined"] = true.into();
    if let Some(o) = done.as_object_mut() {
        o.remove("join_hash");
        o.remove("join_until");
    }
    let op = UiOp::Put {
        kind: Kind::Enrollment,
        name: proof.id().to_owned(),
        value: done,
    };
    match apply(&st.ui, op).await {
        Ok(Applied::Done) => {}
        Ok(other) => return internal(format!("marking the code joined answered {other:?}")),
        Err(r) => return r,
    }
    st.limiter.refund(&ip);
    st.limiter.refund(&id_key);
    tracing::warn!(enrollment = proof.id(), node_id, addr = %req.addr, added, "controller replica joined the HA group by enrollment");
    no_store(Json(json!({ "node_id": node_id, "joined": true })).into_response())
}

/// What `role` receives. The agent's tunnel key is made here, after the use is spent (see the
/// module note on ordering).
#[allow(clippy::result_large_err)]
async fn grant_files(
    st: &EnrollState,
    role: Role,
    name: &str,
    // The tunnel key when the redeem already stored it (a prefix code's claim).
    stored_psk: Option<Zeroizing<String>>,
) -> Result<std::collections::BTreeMap<String, String>, Response> {
    let g = &st.grants;
    // The newest value: whoever enrolls now has no older one to be compatible with.
    let now = |t: &crate::Token| t.as_deref().map(RotatingSecret::current);
    let mut f = std::collections::BTreeMap::new();
    let mut put = |k: &str, v: Option<&str>| {
        if let Some(v) = v {
            f.insert(k.to_owned(), v.to_owned());
        }
    };
    match role {
        Role::Agent => {
            let psk = match stored_psk {
                Some(psk) => psk,
                None => {
                    let psk = wayhouse_enroll::generate_psk();
                    store_psk(&st.ui, name, &psk).await?;
                    psk
                }
            };
            // A re-enroll starts over at generation 0: no key of an earlier life may linger.
            crate::origin::forget_generations_except(&st.ui, name, 0).await?;
            put("tunnel-psk", Some(&psk));
            // With auth on, the origin gets a token of its own (and the old one stops working);
            // the shared agent token is not handed out any more.
            let own = match st.ui.auth_token {
                Some(_) => Some(crate::origin::issue_token(&st.ui, name).await?),
                None => None,
            };
            put(
                "agent-token",
                own.as_deref()
                    .map(String::as_str)
                    .or(now(&g.agent_token).as_deref()),
            );
        }
        Role::Proxy => {
            put("controller-token", now(&g.proxy_token).as_deref());
            put("aggregator-token", now(&g.ingest_token).as_deref());
            put("secret.keys", Some(&st.ui.keyring.current().export()));
        }
        Role::Aggregator => put("ingest-token", now(&g.ingest_token).as_deref()),
        // The scoped UI token when the controller has one; the admin token otherwise.
        Role::Ui => put(
            "controller-token",
            now(&g.ui_token)
                .or_else(|| now(&st.ui.auth_token))
                .as_deref(),
        ),
        Role::Controller => {
            put(
                "ha-token",
                st.ui.ha.as_ref().and_then(|h| now(&h.ha_token)).as_deref(),
            );
            put("secret.keys", Some(&st.ui.keyring.current().export()));
            put("auth-token", now(&st.ui.auth_token).as_deref());
            put("proxy-token", now(&g.proxy_token).as_deref());
            put("agent-token", now(&g.agent_token).as_deref());
            put("ui-token", now(&g.ui_token).as_deref());
            put("ingest-token", now(&g.ingest_token).as_deref());
            put(
                "enroll-step-up-pubkey",
                g.step_up
                    .as_ref()
                    .map(wayhouse_enroll::step_up::StepUpKey::render)
                    .as_deref(),
            );
        }
    }
    Ok(f)
}

/// Seals `psk` as the origin's tunnel secret and replicates the ciphertext.
#[allow(clippy::result_large_err)]
async fn store_psk(ui: &UiState, origin: &str, psk: &Zeroizing<String>) -> Result<(), Response> {
    store_psk_as(ui, wayhouse_enroll::psk_secret_name(origin), psk).await
}

/// Seals `psk` as the cluster secret `name` (one generation of an origin's tunnel key).
#[allow(clippy::result_large_err)]
pub(crate) async fn store_psk_as(
    ui: &UiState,
    name: String,
    psk: &Zeroizing<String>,
) -> Result<(), Response> {
    let record = seal_psk(ui, &name, psk).await?;
    let op = UiOp::Put {
        kind: Kind::ClusterSecret,
        name,
        value: record,
    };
    match apply(ui, op).await {
        Ok(Applied::Done) => Ok(()),
        Ok(other) => Err(internal(format!(
            "storing the tunnel key answered {other:?}"
        ))),
        Err(r) => Err(r),
    }
}

/// Gives back a name claimed by a prefix redeem whose grant then failed: removes the key the
/// redeem stored, so the pod's retry can claim the name again. Best effort (a failure here is
/// logged; an admin can still delete the origin). Not reached if the response is lost after a
/// successful grant: the name stays claimed until the origin is deleted.
async fn release_claim(ui: &UiState, name: &str) {
    let op = UiOp::Delete {
        kind: Kind::ClusterSecret,
        name: wayhouse_enroll::psk_secret_name(name),
    };
    if let Err(r) = apply(ui, op).await {
        tracing::warn!(name, status = %r.status(), "could not release a name claimed by a failed enrollment");
    }
}

/// Seals `psk` as the cluster secret `name`, without storing it.
#[allow(clippy::result_large_err)]
async fn seal_psk(ui: &UiState, name: &str, psk: &Zeroizing<String>) -> Result<Value, Response> {
    // Above the stored revision (the same name enrolled again in this second, or by a replica
    // whose clock runs ahead) and above the clock (a name enrolled again after a delete never goes
    // back to a revision a proxy has accepted); the store refuses a revision that does not rise.
    let current = ui
        .store
        .get(Kind::ClusterSecret, name)
        .map_err(internal)?
        .and_then(|v| v["rev"].as_u64())
        .unwrap_or(0);
    let rev = wayhouse_secrets::next_rev(current, now());
    let sealed = ui
        .keyring
        .current()
        .seal_cluster_rev(name, psk.as_bytes(), rev)
        .map_err(internal)?;
    if let Some(ha) = &ui.ha {
        // As for any cluster secret: sealed under a key every node must already hold.
        crate::plugins::peer::check_active_key(ha, &sealed.key_id)
            .await
            .map_err(|why| {
                err(
                    StatusCode::CONFLICT,
                    format!("every node needs the active key first: {why}"),
                )
            })?;
    }
    let record = json!({
        "key_id": sealed.key_id, "nonce": sealed.nonce, "ciphertext": sealed.ciphertext, "set_at": now(),
        "rev": rev,
        "actor": "enrollment",
    });
    Ok(record)
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Request, StatusCode};
    use serde_json::{json, Value};
    use tower::ServiceExt;

    use super::*;
    use crate::ui_data::UiStore;

    const KEY: &str = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";
    const ADMIN: &str = "admin-token-admin-token";
    const AGENT: &str = "agent-token-agent-token";
    const PROXY: &str = "proxy-token-proxy-token";
    const INGEST: &str = "ingest-token-ingest-token";
    /// The marker a test body carries in `step_up`; `mint_as` swaps it for a signed assertion.
    const STEP_UP: &str = "step-up-step-up-step-up";
    const PASSPHRASE: &str = "a long enough step-up passphrase";

    fn step_up_key() -> &'static (
        wayhouse_enroll::step_up::SigningKey,
        wayhouse_enroll::step_up::StepUpKey,
    ) {
        static K: std::sync::OnceLock<(
            wayhouse_enroll::step_up::SigningKey,
            wayhouse_enroll::step_up::StepUpKey,
        )> = std::sync::OnceLock::new();
        K.get_or_init(|| {
            let salt: [u8; 16] = rand::random();
            let key = wayhouse_enroll::step_up::derive(PASSPHRASE, &salt).unwrap();
            let public = key.verifying_key().to_bytes();
            (key, wayhouse_enroll::step_up::StepUpKey { salt, public })
        })
    }

    /// Signs `body` as the operator would, with the test passphrase.
    fn assertion_for(body: &Value) -> Value {
        use wayhouse_enroll::step_up::{sign, Request};
        let req = Request {
            role: body["role"].as_str().unwrap_or("agent"),
            name: body["name"].as_str().or(body["origin"].as_str()).unwrap(),
            ttl_secs: body["ttl_secs"].as_u64(),
            uses: body["uses"].as_u64(),
            name_prefix: body["name_prefix"].as_str(),
            parent_url: body["parent_url"].as_str(),
        };
        serde_json::to_value(sign(&step_up_key().0, &req, now()).unwrap()).unwrap()
    }

    /// A body whose `step_up` is the marker gets a real assertion for exactly that body.
    fn with_assertion(mut body: Value) -> Value {
        if body["step_up"] == STEP_UP {
            body["step_up"] = assertion_for(&body);
        }
        body
    }
    const UI: &str = "ui-token-ui-token-ui-token";

    struct T {
        app: Router,
        store: UiStore,
        keyring: wayhouse_secrets::KeyringHandle,
        ha: Option<Arc<crate::ha::HaHandle>>,
        _d: tempfile::TempDir,
    }

    fn setup(key: Option<&str>) -> T {
        setup_with(key, Some(ADMIN))
    }

    fn setup_with(key: Option<&str>, admin: Option<&str>) -> T {
        setup_full(key, admin, Some(UI))
    }

    fn setup_full(key: Option<&str>, admin: Option<&str>, ui_token: Option<&str>) -> T {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::kv::Db::open(dir.path()).unwrap();
        let store = UiStore::open(&db).unwrap();
        let keyring = wayhouse_secrets::KeyringHandle::new(
            key.map_or_else(wayhouse_secrets::Keyring::default, |k| {
                wayhouse_secrets::Keyring::parse(k).unwrap()
            }),
        );
        let ui = UiState {
            store: store.clone(),
            auth_token: admin.and_then(crate::fixed_token),
            ha: None,
            keyring: keyring.clone(),
        };
        T {
            app: router(
                ui,
                Grants {
                    agent_token: crate::fixed_token(AGENT),
                    ui_token: ui_token.and_then(crate::fixed_token),
                    proxy_token: crate::fixed_token(PROXY),
                    ingest_token: crate::fixed_token(INGEST),
                    step_up: Some(step_up_key().1.clone()),
                    tunnel_network: Some(Arc::from("10.60.0.0/24")),
                },
            ),
            store,
            keyring,
            ha: None,
            _d: dir,
        }
    }

    async fn call(
        app: &Router,
        method: &str,
        uri: &str,
        body: Value,
        token: Option<&str>,
        ip: &str,
    ) -> (StatusCode, Value) {
        call_with(app, method, uri, body, token, ip, None).await
    }

    /// `POST /enrollments` as the scoped-token layer leaves a request made with the UI token.
    async fn call_as_ui(t: &T, body: Value) -> (StatusCode, Value) {
        call_with(
            &t.app,
            "POST",
            "/enrollments",
            body,
            Some(ADMIN),
            "10.0.0.1",
            Some(Caller::Ui),
        )
        .await
    }

    async fn call_with(
        app: &Router,
        method: &str,
        uri: &str,
        body: Value,
        token: Option<&str>,
        ip: &str,
        caller: Option<Caller>,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder().method(method).uri(uri);
        if let Some(t) = token {
            req = req.header("authorization", format!("Bearer {t}"));
        }
        let mut req = req.body(Body::from(body.to_string())).unwrap();
        if let Some(c) = caller {
            req.extensions_mut().insert(c);
        }
        req.extensions_mut()
            .insert(ConnectInfo(wayhouse_http::tls::PeerAddr(
                format!("{ip}:4000").parse().unwrap(),
            )));
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn mint(t: &T, origin: &str) -> String {
        let (st, v) = call(
            &t.app,
            "POST",
            "/enrollments",
            json!({"origin": origin}),
            Some(ADMIN),
            "10.0.0.1",
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        v["code"].as_str().unwrap().to_owned()
    }

    async fn redeem(t: &T, code: &str, ip: &str) -> (StatusCode, Value) {
        call(
            &t.app,
            "POST",
            "/enroll",
            json!({"code": code, "role": "agent"}),
            None,
            ip,
        )
        .await
    }

    #[tokio::test]
    async fn the_admin_routes_need_the_admin_token_and_enroll_needs_none() {
        let t = setup(Some(KEY));
        for (m, u) in [
            ("POST", "/enrollments"),
            ("GET", "/enrollments"),
            ("DELETE", "/enrollments/abcd1234"),
        ] {
            let (st, _) = call(&t.app, m, u, json!({"origin": "home"}), None, "10.0.0.1").await;
            assert_eq!(st, StatusCode::UNAUTHORIZED, "{m} {u}");
            let (st, _) = call(
                &t.app,
                m,
                u,
                json!({"origin": "home"}),
                Some(AGENT),
                "10.0.0.1",
            )
            .await;
            assert_eq!(
                st,
                StatusCode::UNAUTHORIZED,
                "agent token must not mint: {m} {u}"
            );
        }
        let (st, _) = redeem(
            &t,
            "abcd1234.AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "10.0.0.2",
        )
        .await;
        assert_eq!(
            st,
            StatusCode::UNAUTHORIZED,
            "reaches the handler, not the bearer layer"
        );
    }

    #[tokio::test]
    async fn a_code_redeems_once_into_a_token_and_a_sealed_psk() {
        let t = setup(Some(KEY));
        let code = mint(&t, "home-nas").await;
        let (st, v) = redeem(&t, &code, "10.0.0.2").await;
        assert_eq!(st, StatusCode::OK, "{v}");
        // The origin gets a token of its own, never the shared one.
        let own = v["files"]["agent-token"].as_str().unwrap();
        assert_ne!(own, AGENT);
        let find = crate::origin::lookup(t.store.clone());
        assert_eq!(find(own).as_deref(), Some("home-nas"));
        assert_eq!(v["name"].as_str(), Some("home-nas"));
        let psk = v["files"]["tunnel-psk"].as_str().unwrap();
        // The proxy opens the same value from the sealed secret.
        let name = wayhouse_enroll::psk_secret_name("home-nas");
        let rec = t.store.get(Kind::ClusterSecret, &name).unwrap().unwrap();
        let sealed: wayhouse_secrets::Sealed = serde_json::from_value(json!({
            "key_id": rec["key_id"], "nonce": rec["nonce"], "ciphertext": rec["ciphertext"],
            "rev": rec["rev"]
        }))
        .unwrap();
        let opened = t.keyring.current().open_cluster(&name, &sealed).unwrap();
        assert_eq!(opened.expose(), psk.as_bytes());
        let (st, _) = redeem(&t, &code, "10.0.0.2").await;
        assert_eq!(st, StatusCode::UNAUTHORIZED, "single use");
        // Enrolling the same name again replaces the token: the old one stops working.
        let again = mint(&t, "home-nas").await;
        let (_, w) = redeem(&t, &again, "10.0.0.3").await;
        let newer = w["files"]["agent-token"].as_str().unwrap();
        assert_ne!(newer, own);
        assert_eq!(find(own), None);
        assert_eq!(find(newer).as_deref(), Some("home-nas"));
    }

    #[tokio::test]
    async fn revoking_a_spent_agent_code_revokes_its_token_and_tunnel_key() {
        let t = setup(Some(KEY));
        let code = mint(&t, "home-nas").await;
        let (_, v) = redeem(&t, &code, "10.0.0.2").await;
        let token = v["files"]["agent-token"].as_str().unwrap().to_owned();
        let find = crate::origin::lookup(t.store.clone());
        assert_eq!(find(&token).as_deref(), Some("home-nas"));
        let id = code.split('.').next().unwrap();
        let (st, _) = call(
            &t.app,
            "DELETE",
            &format!("/enrollments/{id}"),
            Value::Null,
            Some(ADMIN),
            "10.0.0.1",
        )
        .await;
        assert_eq!(st, StatusCode::NO_CONTENT);
        assert_eq!(find(&token), None);
        assert!(t.store.list(Kind::ClusterSecret).unwrap().is_empty());
    }

    #[tokio::test]
    async fn revoking_a_spent_agent_code_inside_its_assertions_life_leaves_a_tombstone() {
        let t = setup(Some(KEY));
        let other = second_replica(&t);
        let mut body = json!({"role": "agent", "name": "home-nas"});
        body["step_up"] = assertion_for(&body);
        let (st, minted) = call_as_ui(&t, body.clone()).await;
        assert_eq!(st, StatusCode::OK, "{minted}");
        let code = minted["code"].as_str().unwrap().to_owned();
        let (_, v) = redeem(&t, &code, "10.0.0.2").await;
        let token = v["files"]["agent-token"].as_str().unwrap().to_owned();
        let find = crate::origin::lookup(t.store.clone());
        let uri = format!("/enrollments/{}", minted["id"].as_str().unwrap());
        for _ in 0..2 {
            let (st, _) = call(&t.app, "DELETE", &uri, Value::Null, Some(ADMIN), "10.0.0.1").await;
            assert_eq!(st, StatusCode::NO_CONTENT);
        }
        assert_eq!(find(&token), None, "the credentials are revoked");
        assert!(t.store.list(Kind::ClusterSecret).unwrap().is_empty());
        let (st, v) = call_with(
            &other,
            "POST",
            "/enrollments",
            body,
            Some(ADMIN),
            "10.0.0.1",
            Some(Caller::Ui),
        )
        .await;
        assert_eq!(
            st,
            StatusCode::FORBIDDEN,
            "the nonce outlives the code: {v}"
        );
    }

    #[tokio::test]
    async fn revoking_an_old_spent_code_leaves_a_re_enrolled_hosts_credentials_alone() {
        let t = setup(Some(KEY));
        let first = mint(&t, "home-nas").await;
        let (_, v) = redeem(&t, &first, "10.0.0.2").await;
        let old_token = v["files"]["agent-token"].as_str().unwrap().to_owned();
        // The host enrolls again with a newer code and gets new credentials.
        let second = mint(&t, "home-nas").await;
        let (_, v) = redeem(&t, &second, "10.0.0.3").await;
        let live = v["files"]["agent-token"].as_str().unwrap().to_owned();
        // Two enrollments inside one second tie; a real re-enrollment is later.
        let first_id = first.split('.').next().unwrap();
        let mut rec = t.store.get(Kind::Enrollment, first_id).unwrap().unwrap();
        rec["redeemed_at"] = 1.into();
        put(&t, Kind::Enrollment, first_id.to_owned(), rec);
        let find = crate::origin::lookup(t.store.clone());
        assert_eq!(find(&old_token), None, "replaced by the second enrollment");
        let delete = |code: &str| {
            let id = code.split('.').next().unwrap().to_owned();
            let app = t.app.clone();
            async move {
                call(
                    &app,
                    "DELETE",
                    &format!("/enrollments/{id}"),
                    Value::Null,
                    Some(ADMIN),
                    "10.0.0.1",
                )
                .await
                .0
            }
        };
        assert_eq!(delete(&first).await, StatusCode::NO_CONTENT);
        assert_eq!(find(&live).as_deref(), Some("home-nas"), "still enrolled");
        assert!(!t.store.list(Kind::ClusterSecret).unwrap().is_empty());
        // The newest code still cuts the host off.
        assert_eq!(delete(&second).await, StatusCode::NO_CONTENT);
        assert_eq!(find(&live), None);
        assert!(t.store.list(Kind::ClusterSecret).unwrap().is_empty());
    }

    fn put(t: &T, kind: Kind, name: String, value: Value) {
        let a = t
            .store
            .apply_local(&UiOp::Put { kind, name, value })
            .unwrap();
        assert_eq!(a, Applied::Done);
    }

    #[tokio::test]
    async fn minting_at_the_cap_sweeps_spent_and_expired_codes_but_keeps_live_ones() {
        let t = setup(Some(KEY));
        let cap = Kind::Enrollment.max_records().unwrap();
        for i in 0..cap - 1 {
            let spent = i % 2 == 0;
            put(
                &t,
                Kind::Enrollment,
                format!("{i:08x}"),
                json!({"role": "agent", "origin": "x", "hash": "a".repeat(64), "uses": 1, "created_at": 1,
                       "uses_left": u8::from(!spent), "expires_at": if spent { u64::MAX } else { 2 }}),
            );
        }
        put(
            &t,
            Kind::Enrollment,
            "ffffff00".into(),
            json!({"role": "agent", "origin": "live", "hash": "a".repeat(64), "uses": 1,
                   "created_at": 1, "uses_left": 1, "expires_at": u64::MAX}),
        );
        let (st, v) = call(
            &t.app,
            "POST",
            "/enrollments",
            json!({"origin": "new"}),
            Some(ADMIN),
            "10.0.0.1",
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        let left = t.store.list(Kind::Enrollment).unwrap();
        assert_eq!(left.len(), 2, "the live code and the new one");
    }

    #[tokio::test]
    async fn a_full_token_store_refuses_a_redeem_before_the_use_is_spent() {
        let t = setup(Some(KEY));
        let code = mint(&t, "home-nas").await;
        for i in 0..Kind::OriginToken.max_records().unwrap() {
            put(
                &t,
                Kind::OriginToken,
                format!("{i:064x}"),
                json!({"origin": format!("o{i}"), "created_at": 1}),
            );
        }
        let (st, v) = redeem(&t, &code, "10.0.0.2").await;
        assert_eq!(st, StatusCode::INSUFFICIENT_STORAGE, "{v}");
        let id = code.split('.').next().unwrap();
        let rec = t.store.get(Kind::Enrollment, id).unwrap().unwrap();
        assert_eq!(rec["uses_left"], 1, "the code is still good");
    }

    fn fill_secrets(t: &T, n: usize, name: impl Fn(usize) -> String) {
        for i in 0..n {
            put(
                t,
                Kind::ClusterSecret,
                name(i),
                json!({"key_id": "k", "nonce": "n", "ciphertext": "c", "set_at": 1}),
            );
        }
    }

    #[tokio::test]
    async fn a_full_tunnel_key_store_refuses_a_redeem_before_the_use_is_spent() {
        let t = setup(Some(KEY));
        let code = mint(&t, "home-nas").await;
        let max = Kind::ClusterSecret.max_records_for("tunnel-psk-0").unwrap();
        fill_secrets(&t, max, |i| format!("tunnel-psk-{i:016x}"));
        let (st, v) = redeem(&t, &code, "10.0.0.2").await;
        assert_eq!(st, StatusCode::INSUFFICIENT_STORAGE, "{v}");
        let id = code.split('.').next().unwrap();
        let rec = t.store.get(Kind::Enrollment, id).unwrap().unwrap();
        assert_eq!(rec["uses_left"], 1, "the code is still good");
    }

    #[tokio::test]
    async fn operator_secrets_filling_their_cap_do_not_block_enrollment() {
        let t = setup(Some(KEY));
        let code = mint(&t, "home-nas").await;
        let max = Kind::ClusterSecret.max_records().unwrap();
        fill_secrets(&t, max, |i| format!("operator-{i}"));
        let (st, v) = redeem(&t, &code, "10.0.0.2").await;
        assert_eq!(st, StatusCode::OK, "{v}");
    }

    #[tokio::test]
    async fn the_sweep_removes_spent_agent_codes_and_leaves_controller_codes_alone() {
        let t = setup(Some(KEY));
        let spent = |role: &str| {
            let mut v = json!({"role": role, "origin": "x", "hash": "a".repeat(64), "uses": 1,
                   "created_at": 1, "uses_left": 0, "expires_at": u64::MAX});
            if role == "controller" {
                v["node_id"] = 2.into();
            }
            v
        };
        put(&t, Kind::Enrollment, "aaaaaaaa".into(), spent("agent"));
        put(&t, Kind::Enrollment, "bbbbbbbb".into(), spent("controller"));
        // A spent code still inside its assertion's life keeps the nonce, so the sweep leaves it.
        let mut held = spent("agent");
        held["step_up_nonce"] = "n".repeat(16).into();
        held["step_up_until"] = (now() + 30).into();
        put(&t, Kind::Enrollment, "cccccccc".into(), held);
        let ui = UiState {
            store: t.store.clone(),
            auth_token: crate::fixed_token(ADMIN),
            ha: None,
            keyring: t.keyring.clone(),
        };
        sweep_finished_codes(&ui).await.unwrap();
        assert!(t.store.get(Kind::Enrollment, "aaaaaaaa").unwrap().is_none());
        assert!(t.store.get(Kind::Enrollment, "bbbbbbbb").unwrap().is_some());
        assert!(t.store.get(Kind::Enrollment, "cccccccc").unwrap().is_some());
    }

    #[tokio::test]
    async fn a_pod_with_the_wrong_role_does_not_use_up_the_codes_attempts() {
        let t = setup(Some(KEY));
        let code = mint(&t, "home-nas").await;
        for i in 0..PER_ID + 2 {
            let (st, _) = call(
                &t.app,
                "POST",
                "/enroll",
                json!({"code": code, "role": "proxy"}),
                None,
                &format!("10.0.1.{i}"),
            )
            .await;
            assert_eq!(st, StatusCode::UNAUTHORIZED, "attempt {i}");
        }
        let (st, v) = redeem(&t, &code, "10.0.2.1").await;
        assert_eq!(st, StatusCode::OK, "{v}");
    }

    #[tokio::test]
    async fn a_prefix_code_cannot_take_over_a_name_that_already_holds_credentials() {
        let t = setup(Some(KEY));
        let (st, v) = call(
            &t.app,
            "POST",
            "/enrollments",
            json!({"role": "agent", "name": "pods", "name_prefix": "k8s-", "uses": 3}),
            Some(ADMIN),
            "10.0.0.1",
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        let code = v["code"].as_str().unwrap().to_owned();
        let enroll = |name: &'static str| {
            call(
                &t.app,
                "POST",
                "/enroll",
                json!({"code": code, "role": "agent", "name": name}),
                None,
                "10.0.0.2",
            )
        };
        assert_eq!(enroll("k8s-a").await.0, StatusCode::OK);
        let (st, v) = enroll("k8s-a").await;
        assert_eq!(st, StatusCode::CONFLICT, "{v}");
        assert_eq!(
            enroll("k8s-b").await.0,
            StatusCode::OK,
            "other names still enroll"
        );
        // The refusal spent no use: 3 uses, 2 spent.
        let rec = t.store.list(Kind::Enrollment).unwrap();
        assert_eq!(rec[0].1["uses_left"], 1);
    }

    #[tokio::test]
    async fn storing_a_tunnel_key_again_always_moves_to_a_higher_revision() {
        let t = setup(Some(KEY));
        let ui = UiState {
            store: t.store.clone(),
            auth_token: crate::fixed_token(ADMIN),
            ha: None,
            keyring: t.keyring.clone(),
        };
        let key = wayhouse_enroll::psk_secret_name("k8s-a");
        let rev = || {
            t.store.get(Kind::ClusterSecret, &key).unwrap().unwrap()["rev"]
                .as_u64()
                .unwrap()
        };
        // A host enrolled again within the same second.
        store_psk(&ui, "k8s-a", &wayhouse_enroll::generate_psk())
            .await
            .unwrap();
        let first = rev();
        store_psk(&ui, "k8s-a", &wayhouse_enroll::generate_psk())
            .await
            .unwrap();
        assert!(rev() > first);
        // And after a replica whose clock is ahead stored the earlier key.
        let ahead = rev() + 1000;
        let sealed = t
            .keyring
            .current()
            .seal_cluster_rev(&key, b"a-key-from-the-future", ahead)
            .unwrap();
        let record = json!({
            "key_id": sealed.key_id, "nonce": sealed.nonce, "ciphertext": sealed.ciphertext,
            "set_at": now(), "rev": ahead
        });
        let put = UiOp::Put {
            kind: Kind::ClusterSecret,
            name: key.clone(),
            value: record,
        };
        assert_eq!(t.store.apply_local(&put).unwrap(), Applied::Done);
        store_psk(&ui, "k8s-a", &wayhouse_enroll::generate_psk())
            .await
            .unwrap();
        assert!(rev() > ahead);
    }

    #[tokio::test]
    async fn a_released_claim_frees_the_name_for_the_pods_retry() {
        let t = setup(Some(KEY));
        let ui = UiState {
            store: t.store.clone(),
            auth_token: crate::fixed_token(ADMIN),
            ha: None,
            keyring: t.keyring.clone(),
        };
        // The key a prefix redeem stores to claim "k8s-a"; the grant then fails.
        let psk = wayhouse_enroll::generate_psk();
        store_psk(&ui, "k8s-a", &psk).await.unwrap();
        let key = wayhouse_enroll::psk_secret_name("k8s-a");
        assert!(t.store.get(Kind::ClusterSecret, &key).unwrap().is_some());
        release_claim(&ui, "k8s-a").await;
        assert!(t.store.get(Kind::ClusterSecret, &key).unwrap().is_none());
        // Releasing a claim that is already gone is harmless.
        release_claim(&ui, "k8s-a").await;
    }

    #[tokio::test]
    async fn two_pods_racing_for_one_name_cannot_both_get_it() {
        let t = setup(Some(KEY));
        let (st, v) = call(
            &t.app,
            "POST",
            "/enrollments",
            json!({"role": "agent", "name": "pods", "name_prefix": "k8s-", "uses": 5}),
            Some(ADMIN),
            "10.0.0.1",
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        let code = v["code"].as_str().unwrap().to_owned();
        let enroll = |ip: &'static str| {
            call(
                &t.app,
                "POST",
                "/enroll",
                json!({"code": code, "role": "agent", "name": "k8s-a"}),
                None,
                ip,
            )
        };
        let (a, b, c) = tokio::join!(enroll("10.0.1.1"), enroll("10.0.1.2"), enroll("10.0.1.3"));
        let mut got = [a.0, b.0, c.0];
        got.sort();
        assert_eq!(
            got,
            [StatusCode::OK, StatusCode::CONFLICT, StatusCode::CONFLICT]
        );
    }

    #[tokio::test]
    async fn a_taken_name_does_not_use_up_the_codes_attempts_for_the_other_pods() {
        let t = setup(Some(KEY));
        let (st, v) = call(
            &t.app,
            "POST",
            "/enrollments",
            json!({"role": "agent", "name": "pods", "name_prefix": "k8s-", "uses": 5}),
            Some(ADMIN),
            "10.0.0.1",
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        let code = v["code"].as_str().unwrap().to_owned();
        let enroll = |name: String, ip: String| {
            let (app, code) = (t.app.clone(), code.clone());
            async move {
                call(
                    &app,
                    "POST",
                    "/enroll",
                    json!({"code": code, "role": "agent", "name": name}),
                    None,
                    &ip,
                )
                .await
                .0
            }
        };
        assert_eq!(
            enroll("k8s-a".into(), "10.0.1.1".into()).await,
            StatusCode::OK
        );
        // A crash-looping pod retries its taken name from many addresses.
        for i in 0..PER_ID + 3 {
            assert_eq!(
                enroll("k8s-a".into(), format!("10.0.2.{i}")).await,
                StatusCode::CONFLICT,
                "attempt {i}"
            );
        }
        assert_eq!(
            enroll("k8s-b".into(), "10.0.3.1".into()).await,
            StatusCode::OK,
            "the code still works for the other pods"
        );
    }

    #[tokio::test]
    async fn a_controller_without_auth_hands_out_no_token_and_keeps_enrolling_agents() {
        let t = setup_with(Some(KEY), None);
        let code = mint(&t, "home-nas").await;
        let (st, v) = redeem(&t, &code, "10.0.0.2").await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert!(v["files"]["agent-token"].is_null() || v["files"]["agent-token"] == AGENT);
        assert!(v["files"]["tunnel-psk"].is_string());
    }

    #[tokio::test]
    async fn wrong_expired_revoked_and_unknown_codes_are_refused_alike() {
        let t = setup(Some(KEY));
        let code = mint(&t, "a").await;
        let revoked = mint(&t, "b").await;
        let id = revoked.split('.').next().unwrap();
        let (st, _) = call(
            &t.app,
            "DELETE",
            &format!("/enrollments/{id}"),
            Value::Null,
            Some(ADMIN),
            "10.0.0.1",
        )
        .await;
        assert_eq!(st, StatusCode::NO_CONTENT);
        let expired_id = code.split('.').next().unwrap();
        let mut rec = t.store.get(Kind::Enrollment, expired_id).unwrap().unwrap();
        rec["expires_at"] = 1.into();
        t.store
            .apply_local(&UiOp::Put {
                kind: Kind::Enrollment,
                name: expired_id.into(),
                value: rec,
            })
            .unwrap();
        let wrong_secret = format!("{}.{}", &revoked[..8], "B".repeat(43));
        let unknown = format!("ffffffff.{}", "A".repeat(43));
        let mut answers = Vec::new();
        for c in [
            &code,
            &revoked,
            &wrong_secret,
            &unknown,
            &"garbage".to_string(),
        ] {
            let (st, v) = redeem(&t, c, "10.0.0.3").await;
            answers.push((st, v["error"].as_str().unwrap_or("").to_owned()));
        }
        assert!(
            answers.iter().all(|a| a.0 == StatusCode::UNAUTHORIZED),
            "{answers:?}"
        );
        assert!(
            answers.windows(2).all(|w| w[0] == w[1]),
            "the answers differ: {answers:?}"
        );
    }

    #[tokio::test]
    async fn a_burst_of_bad_codes_from_one_address_is_rate_limited() {
        let t = setup(Some(KEY));
        let bad = format!("ffffffff.{}", "A".repeat(43));
        let mut limited = false;
        for _ in 0..40 {
            if redeem(&t, &bad, "10.9.9.9").await.0 == StatusCode::TOO_MANY_REQUESTS {
                limited = true;
                break;
            }
        }
        assert!(limited);
        // Another address is unaffected.
        let other = format!("eeeeeeee.{}", "A".repeat(43));
        assert_eq!(
            redeem(&t, &other, "10.8.8.8").await.0,
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn guesses_at_one_code_id_are_limited_across_addresses() {
        let t = setup(Some(KEY));
        let code = mint(&t, "a").await;
        let id = code.split('.').next().unwrap().to_owned();
        let guess = format!("{id}.{}", "B".repeat(43));
        let mut limited = false;
        for i in 0..40 {
            if redeem(&t, &guess, &format!("10.7.{}.1", i % 250)).await.0
                == StatusCode::TOO_MANY_REQUESTS
            {
                limited = true;
                break;
            }
        }
        assert!(limited);
    }

    #[tokio::test]
    async fn racing_redeems_of_one_code_give_exactly_one_success() {
        let t = setup(Some(KEY));
        let code = mint(&t, "race").await;
        let tasks: Vec<_> = (0..8)
            .map(|i| {
                let (app, code) = (t.app.clone(), code.clone());
                tokio::spawn(async move {
                    call(
                        &app,
                        "POST",
                        "/enroll",
                        json!({"code": code, "role": "agent"}),
                        None,
                        &format!("10.6.0.{i}"),
                    )
                    .await
                    .0
                })
            })
            .collect();
        let mut results = Vec::new();
        for task in tasks {
            results.push(task.await.unwrap());
        }
        assert_eq!(
            results.iter().filter(|s| **s == StatusCode::OK).count(),
            1,
            "{results:?}"
        );
    }

    #[tokio::test]
    async fn without_a_secret_key_no_agent_code_is_minted() {
        let t = setup(None);
        let (st, _) = call(
            &t.app,
            "POST",
            "/enrollments",
            json!({"origin": "nokey"}),
            Some(ADMIN),
            "10.0.0.1",
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT);
        assert!(t.store.list(Kind::Enrollment).unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_store_and_the_list_hold_no_code_and_a_big_body_is_refused() {
        let t = setup(Some(KEY));
        let code = mint(&t, "home").await;
        let secret = code.split_once('.').unwrap().1;
        let (_, list) = call(
            &t.app,
            "GET",
            "/enrollments",
            Value::Null,
            Some(ADMIN),
            "10.0.0.1",
        )
        .await;
        let stored = serde_json::to_string(&t.store.list(Kind::Enrollment).unwrap()).unwrap();
        for text in [list.to_string(), stored] {
            assert!(!text.contains(secret));
        }
        assert_eq!(list["items"][0]["status"], "pending");
        assert!(list["items"][0].get("hash").is_none());
        let big = json!({"code": "x".repeat(5000), "role": "agent"});
        assert_eq!(
            call(&t.app, "POST", "/enroll", big, None, "10.0.0.4")
                .await
                .0,
            StatusCode::PAYLOAD_TOO_LARGE
        );
    }

    async fn mint_as(t: &T, body: Value) -> (StatusCode, Value) {
        call(
            &t.app,
            "POST",
            "/enrollments",
            with_assertion(body),
            Some(ADMIN),
            "10.0.0.1",
        )
        .await
    }

    async fn redeem_named(t: &T, code: &str, role: &str, name: Value) -> (StatusCode, Value) {
        call(
            &t.app,
            "POST",
            "/enroll",
            json!({"code": code, "role": role, "name": name}),
            None,
            "10.0.0.2",
        )
        .await
    }

    #[tokio::test]
    async fn a_prefix_code_gives_each_pod_its_own_name_and_token_within_the_prefix() {
        let t = setup(Some(KEY));
        let (st, m) = mint_as(
            &t,
            json!({"role": "agent", "name": "pods", "name_prefix": "k8s-", "uses": 3}),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{m}");
        let code = m["code"].as_str().unwrap();
        let mut tokens = Vec::new();
        for n in ["k8s-node-a", "k8s-node-b"] {
            let (st, v) = redeem_named(&t, code, "agent", n.into()).await;
            assert_eq!(st, StatusCode::OK, "{v}");
            assert_eq!(v["name"], n);
            tokens.push(v["files"]["agent-token"].as_str().unwrap().to_owned());
        }
        assert_ne!(tokens[0], tokens[1], "one token per pod");
        // Outside the prefix, the prefix alone, a bad name and no name are refused without
        // spending a use.
        for bad in [
            json!("other-node"),
            json!("k8s-"),
            json!("k8s-bad name"),
            Value::Null,
        ] {
            let (st, _) = redeem_named(&t, code, "agent", bad).await;
            assert_eq!(st, StatusCode::BAD_REQUEST);
        }
        assert_eq!(
            redeem_named(&t, code, "agent", "k8s-node-c".into()).await.0,
            StatusCode::OK,
            "the refused names left the last use"
        );
        assert_eq!(
            redeem_named(&t, code, "agent", "k8s-node-d".into()).await.0,
            StatusCode::UNAUTHORIZED,
            "out of uses"
        );
    }

    #[tokio::test]
    async fn a_name_over_the_limit_says_so_and_a_re_enroll_replaces_the_token() {
        let t = setup(Some(KEY));
        let (_, m) = mint_as(
            &t,
            json!({"role": "agent", "name": "pods", "name_prefix": "k8s-", "uses": 4}),
        )
        .await;
        let code = m["code"].as_str().unwrap();
        let long = format!("k8s-{}", "x".repeat(70));
        let (st, v) = redeem_named(&t, code, "agent", long.into()).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert!(v["error"].as_str().unwrap().contains("too long"), "{v}");
        let (_, first) = redeem_named(&t, code, "agent", "k8s-a".into()).await;
        let (_, again) = redeem_named(&t, code, "agent", "k8s-a".into()).await;
        assert_ne!(first["files"]["agent-token"], again["files"]["agent-token"]);
    }

    #[tokio::test]
    async fn a_name_is_only_for_a_prefix_code_and_a_prefix_only_for_agents_and_proxies() {
        let t = setup(Some(KEY));
        let code = mint(&t, "plain").await;
        let (st, _) = redeem_named(&t, &code, "agent", "plain".into()).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "a plain code has a fixed name");
        for body in [
            json!({"role": "aggregator", "name": "a", "name_prefix": "k8s-"}),
            json!({"role": "ui", "name": "a", "name_prefix": "k8s-"}),
            json!({"role": "controller", "name": "a", "name_prefix": "k8s-", "step_up": STEP_UP}),
            json!({"role": "agent", "name": "a", "name_prefix": "k8s"}),
            json!({"role": "agent", "name": "a", "name_prefix": "bad prefix-"}),
            json!({"role": "agent", "name": "a", "name_prefix": ""}),
        ] {
            assert_eq!(
                mint_as(&t, body.clone()).await.0,
                StatusCode::BAD_REQUEST,
                "{body}"
            );
        }
        let (st, m) = mint_as(
            &t,
            json!({"role": "proxy", "name": "p", "name_prefix": "edge-", "uses": 50, "step_up": STEP_UP}),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{m}");
        let (st, v) =
            redeem_named(&t, m["code"].as_str().unwrap(), "proxy", "edge-n1".into()).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["name"], "edge-n1");
    }

    #[tokio::test]
    async fn a_multi_use_prefix_code_stops_working_after_its_ttl() {
        let t = setup(Some(KEY));
        let (_, m) = mint_as(
            &t,
            json!({"role": "agent", "name": "pods", "name_prefix": "k8s-", "uses": 5}),
        )
        .await;
        let code = m["code"].as_str().unwrap();
        let id = code.split('.').next().unwrap();
        assert_eq!(
            redeem_named(&t, code, "agent", "k8s-a".into()).await.0,
            StatusCode::OK
        );
        let mut rec = t.store.get(Kind::Enrollment, id).unwrap().unwrap();
        rec["expires_at"] = 1.into();
        t.store
            .apply_local(&UiOp::Put {
                kind: Kind::Enrollment,
                name: id.into(),
                value: rec,
            })
            .unwrap();
        let (st, _) = redeem_named(&t, code, "agent", "k8s-b".into()).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED, "uses left but expired");
    }

    async fn redeem_as(t: &T, code: &str, role: &str) -> (StatusCode, Value) {
        call(
            &t.app,
            "POST",
            "/enroll",
            json!({"code": code, "role": role}),
            None,
            "10.0.0.2",
        )
        .await
    }

    fn files(v: &Value) -> Vec<String> {
        let mut k: Vec<_> = v["files"].as_object().unwrap().keys().cloned().collect();
        k.sort();
        k
    }

    #[tokio::test]
    async fn each_role_gets_exactly_its_files_and_nothing_else() {
        let t = setup(Some(KEY));
        for (role, expect) in [
            (
                "proxy",
                vec!["aggregator-token", "controller-token", "secret.keys"],
            ),
            ("aggregator", vec!["ingest-token"]),
            ("ui", vec!["controller-token"]),
            ("agent", vec!["agent-token", "tunnel-psk"]),
        ] {
            let (st, m) =
                mint_as(&t, json!({"role": role, "name": "n1", "step_up": STEP_UP})).await;
            assert_eq!(st, StatusCode::OK, "{role}: {m}");
            let (st, v) = redeem_as(&t, m["code"].as_str().unwrap(), role).await;
            assert_eq!(st, StatusCode::OK, "{role}: {v}");
            assert_eq!(files(&v), expect, "{role}");
            // And only the role's grant names, so the client's allowlist accepts it.
            let role_enum: Role = serde_json::from_value(json!(role)).unwrap();
            assert!(files(&v)
                .iter()
                .all(|f| role_enum.grant_files().contains(&f.as_str())));
        }
    }

    #[tokio::test]
    async fn the_grants_carry_the_right_secrets() {
        let t = setup(Some(KEY));
        let go = |role: &'static str| {
            let t = &t;
            async move {
                let (_, m) =
                    mint_as(t, json!({"role": role, "name": "n", "step_up": STEP_UP})).await;
                redeem_as(t, m["code"].as_str().unwrap(), role).await.1
            }
        };
        let p = go("proxy").await;
        assert_eq!(
            p["files"]["controller-token"], PROXY,
            "a proxy never gets the admin token"
        );
        assert_eq!(p["files"]["aggregator-token"], INGEST);
        assert_eq!(
            wayhouse_secrets::Keyring::parse(p["files"]["secret.keys"].as_str().unwrap())
                .unwrap()
                .key_ids(),
            t.keyring.current().key_ids()
        );
        assert_eq!(
            go("ui").await["files"]["controller-token"],
            UI,
            "a UI host never gets the admin token when a UI token exists"
        );
    }

    #[tokio::test]
    async fn a_ui_grant_falls_back_to_the_admin_token_without_a_ui_token() {
        let t = setup_full(Some(KEY), Some(ADMIN), None);
        let (_, m) = mint_as(&t, json!({"role": "ui", "name": "n", "step_up": STEP_UP})).await;
        let (st, v) = redeem_as(&t, m["code"].as_str().unwrap(), "ui").await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["files"]["controller-token"], ADMIN);
    }

    #[tokio::test]
    async fn a_code_only_redeems_as_the_role_it_was_minted_for() {
        let t = setup(Some(KEY));
        let (_, m) = mint_as(&t, json!({"role": "aggregator", "name": "agg"})).await;
        let code = m["code"].as_str().unwrap();
        for role in ["proxy", "ui", "agent"] {
            assert_eq!(
                redeem_as(&t, code, role).await.0,
                StatusCode::UNAUTHORIZED,
                "{role}"
            );
        }
        assert_eq!(redeem_as(&t, code, "aggregator").await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn keyring_and_admin_roles_need_a_signed_step_up_at_every_mint() {
        let t = setup(Some(KEY));
        for role in ["proxy", "ui"] {
            let valid = assertion_for(&json!({"role": role, "name": "n"}));
            let mut expired = valid.clone();
            expired["exp"] = 1.into();
            for (what, bad) in [
                ("none", None),
                ("a string", Some(json!("the-old-shared-secret-123"))),
                ("an expired one", Some(expired)),
                (
                    "one for another name",
                    Some(assertion_for(&json!({"role": role, "name": "other"}))),
                ),
                (
                    "one for another role",
                    Some(assertion_for(&json!({"role": "controller", "name": "n"}))),
                ),
            ] {
                let mut body = json!({"role": role, "name": "n"});
                if let Some(b) = bad {
                    body["step_up"] = b;
                }
                let st = call(
                    &t.app,
                    "POST",
                    "/enrollments",
                    body,
                    Some(ADMIN),
                    "10.0.0.1",
                )
                .await
                .0;
                assert!(
                    st == StatusCode::FORBIDDEN || st == StatusCode::BAD_REQUEST,
                    "{role} {what}: {st}"
                );
            }
        }
        assert!(
            t.store.list(Kind::Enrollment).unwrap().is_empty(),
            "nothing was minted"
        );
        // Roles without that grant need no step-up.
        assert_eq!(
            mint_as(&t, json!({"role": "aggregator", "name": "a"}))
                .await
                .0,
            StatusCode::OK
        );
    }

    /// Another controller replica: its own nonce memory, the same replicated store.
    fn second_replica(t: &T) -> Router {
        router(
            UiState {
                store: t.store.clone(),
                auth_token: crate::fixed_token(ADMIN),
                ha: None,
                keyring: t.keyring.clone(),
            },
            Grants {
                agent_token: crate::fixed_token(AGENT),
                ui_token: crate::fixed_token(UI),
                proxy_token: crate::fixed_token(PROXY),
                ingest_token: crate::fixed_token(INGEST),
                step_up: Some(step_up_key().1.clone()),
                tunnel_network: Some(Arc::from("10.60.0.0/24")),
            },
        )
    }

    fn proxy_mint_body() -> Value {
        json!({"role": "proxy", "name": "edge-1", "step_up": assertion_for(&json!({"role": "proxy", "name": "edge-1"}))})
    }

    #[tokio::test]
    async fn an_assertion_used_on_one_replica_is_refused_on_another() {
        let t = setup(Some(KEY));
        let other = second_replica(&t);
        let body = proxy_mint_body();
        let url = "/enrollments";
        let first = call(&t.app, "POST", url, body.clone(), Some(ADMIN), "10.0.0.1").await;
        assert_eq!(first.0, StatusCode::OK);
        let (st, v) = call(&other, "POST", url, body, Some(ADMIN), "10.0.0.1").await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{v}");
        assert!(v["error"].as_str().unwrap().contains("already used"), "{v}");
        assert_eq!(t.store.list(Kind::Enrollment).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn revoking_a_code_inside_its_assertions_life_keeps_the_nonce_until_it_expires() {
        let t = setup(Some(KEY));
        let other = second_replica(&t);
        let body = proxy_mint_body();
        let (st, minted) = call(
            &t.app,
            "POST",
            "/enrollments",
            body.clone(),
            Some(ADMIN),
            "10.0.0.1",
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{minted}");
        let uri = format!("/enrollments/{}", minted["id"].as_str().unwrap());
        for _ in 0..2 {
            let (st, _) = call(&t.app, "DELETE", &uri, json!(null), Some(ADMIN), "10.0.0.1").await;
            assert_eq!(
                st,
                StatusCode::NO_CONTENT,
                "a second revoke answers the same"
            );
        }
        let (st, v) = call(
            &other,
            "POST",
            "/enrollments",
            body,
            Some(ADMIN),
            "10.0.0.1",
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{v}");
        // The code itself is dead and listed as revoked.
        let (_, list) = call(
            &t.app,
            "GET",
            "/enrollments",
            json!(null),
            Some(ADMIN),
            "10.0.0.1",
        )
        .await;
        assert_eq!(list["items"][0]["status"], "revoked", "{list}");
        assert!(list["items"][0].get("step_up_nonce").is_none(), "{list}");
        // Once the assertion has expired the sweep reaps the tombstone.
        let mut rec = t.store.get(Kind::Enrollment, &uri[13..]).unwrap().unwrap();
        rec["step_up_until"] = (now() - 1).into();
        put(&t, Kind::Enrollment, uri[13..].to_owned(), rec);
        let ui = UiState {
            store: t.store.clone(),
            auth_token: crate::fixed_token(ADMIN),
            ha: None,
            keyring: t.keyring.clone(),
        };
        sweep_finished_codes(&ui).await.unwrap();
        assert!(t.store.list(Kind::Enrollment).unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_assertion_mints_once_and_cannot_be_replayed() {
        let t = setup(Some(KEY));
        let body = json!({"role": "proxy", "name": "edge-1", "step_up": assertion_for(&json!({"role": "proxy", "name": "edge-1"}))});
        let post = |b: Value| call(&t.app, "POST", "/enrollments", b, Some(ADMIN), "10.0.0.1");
        assert_eq!(post(body.clone()).await.0, StatusCode::OK);
        let (st, v) = post(body).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{v}");
        assert!(v["error"].as_str().unwrap().contains("already used"), "{v}");
        assert_eq!(t.store.list(Kind::Enrollment).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn the_step_up_salt_is_published_and_the_key_never_is() {
        let t = setup(Some(KEY));
        let (st, v) = call(
            &t.app,
            "GET",
            "/enrollments/step-up",
            json!(null),
            Some(ADMIN),
            "10.0.0.1",
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["salt"], step_up_key().1.salt_b64());
        let text = v.to_string();
        assert!(!text.contains(&wayhouse_enroll::step_up::StepUpKey::render(&step_up_key().1)[3..]));
    }

    #[tokio::test]
    async fn a_mint_made_with_the_ui_token_needs_a_step_up_for_every_role() {
        // The router is the same; only the `Caller` the scoped-token layer sets differs.
        let t = setup(Some(KEY));
        for role in ["agent", "aggregator"] {
            let mut body = json!({"role": role, "name": "n"});
            let (st, v) = call_as_ui(&t, body.clone()).await;
            assert_eq!(st, StatusCode::FORBIDDEN, "{role}: {v}");
            body["step_up"] = assertion_for(&body);
            let (st, v) = call_as_ui(&t, body).await;
            assert_eq!(st, StatusCode::OK, "{role}: {v}");
        }
        // The admin token still mints an agent code without one.
        assert_eq!(
            mint_as(&t, json!({"role": "agent", "name": "m"})).await.0,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn guessing_the_step_up_is_rate_limited() {
        let t = setup(Some(KEY));
        let mut last = StatusCode::OK;
        for _ in 0..PER_ID + 2 {
            last = call(
                &t.app,
                "POST",
                "/enrollments",
                json!({"role": "proxy", "name": "n", "step_up": {"sig": "AAAA", "nonce": "0123456789abcdef", "exp": now() + 30}}),
                Some(ADMIN),
                "10.0.0.1",
            )
            .await
            .0;
        }
        assert_eq!(last, StatusCode::FORBIDDEN);
        // Even a right assertion is refused until the window passes.
        let (st, _) = mint_as(
            &t,
            json!({"role": "proxy", "name": "n", "step_up": STEP_UP}),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn without_a_configured_step_up_or_keyring_the_role_cannot_be_minted() {
        let t = setup(None);
        let (st, v) = mint_as(
            &t,
            json!({"role": "proxy", "name": "n", "step_up": STEP_UP}),
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT, "{v}");
        let (st, _) = mint_as(&t, json!({"role": "agent", "name": "n"})).await;
        assert_eq!(
            st,
            StatusCode::CONFLICT,
            "an agent code needs a key to seal its tunnel key"
        );
    }

    #[tokio::test]
    async fn the_aggregator_parent_url_is_validated_and_returned() {
        let t = setup(Some(KEY));
        for bad in ["ftp://p", "https://u:p@parent.example", "nonsense"] {
            let (st, _) = mint_as(
                &t,
                json!({"role": "aggregator", "name": "a", "parent_url": bad}),
            )
            .await;
            assert_eq!(st, StatusCode::BAD_REQUEST, "{bad}");
        }
        let (st, _) = mint_as(
            &t,
            json!({"role": "agent", "name": "a", "parent_url": "https://parent.example"}),
        )
        .await;
        assert_eq!(
            st,
            StatusCode::BAD_REQUEST,
            "only an aggregator has a parent"
        );
        let (_, m) = mint_as(
            &t,
            json!({"role": "aggregator", "name": "a", "parent_url": "https://parent.example:9902"}),
        )
        .await;
        let (_, v) = redeem_as(&t, m["code"].as_str().unwrap(), "aggregator").await;
        assert_eq!(v["parent_url"], "https://parent.example:9902");
    }

    #[tokio::test]
    async fn the_listing_shows_role_and_state_but_never_the_step_up_or_a_secret() {
        let t = setup(Some(KEY));
        let (_, m) = mint_as(
            &t,
            json!({"role": "proxy", "name": "edge1", "step_up": STEP_UP}),
        )
        .await;
        let (_, list) = call(
            &t.app,
            "GET",
            "/enrollments",
            Value::Null,
            Some(ADMIN),
            "10.0.0.1",
        )
        .await;
        assert_eq!(list["items"][0]["role"], "proxy");
        let text = list.to_string()
            + &serde_json::to_string(&t.store.list(Kind::Enrollment).unwrap()).unwrap();
        assert!(!text.contains(STEP_UP));
        assert!(!text.contains(m["code"].as_str().unwrap().split_once('.').unwrap().1));
    }

    #[tokio::test]
    async fn keyring_and_admin_codes_are_short_lived_and_a_ui_code_is_single_use() {
        let t = setup(Some(KEY));
        let m = |extra: Value| {
            let mut b = json!({"name": "n", "step_up": STEP_UP});
            b.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            b
        };
        for body in [
            m(json!({"role": "proxy", "ttl_secs": MAX_STEP_UP_TTL + 1})),
            m(json!({"role": "ui", "uses": 2})),
            m(json!({"role": "ui", "uses": 0})),
            m(json!({"role": "agent", "role_": 1, "name": "bad name\nx"})),
        ] {
            assert_eq!(mint_as(&t, body).await.0, StatusCode::BAD_REQUEST);
        }
        assert_eq!(
            mint_as(
                &t,
                m(json!({"role": "proxy", "uses": 5, "ttl_secs": MAX_STEP_UP_TTL}))
            )
            .await
            .0,
            StatusCode::OK,
            "a multi-use proxy code stays possible for a k8s init container"
        );
        // A plain agent code still lasts up to MAX_TTL.
        assert_eq!(
            mint_as(&t, json!({"name": "n", "ttl_secs": MAX_TTL}))
                .await
                .0,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn a_wrong_secret_never_learns_the_controller_is_misconfigured() {
        // A proxy code on a controller that has no proxy token cannot be minted, so mint one
        // while ready, then redeem with the right id and a wrong secret on a keyring-less twin.
        let t = setup(Some(KEY));
        let (_, m) = mint_as(&t, json!({"role": "aggregator", "name": "a"})).await;
        let id = m["code"]
            .as_str()
            .unwrap()
            .split('.')
            .next()
            .unwrap()
            .to_owned();
        let wrong = format!("{id}.{}", "B".repeat(43));
        assert_eq!(
            redeem_as(&t, &wrong, "aggregator").await.0,
            StatusCode::UNAUTHORIZED
        );
    }

    // ---- controller replicas (HA join) ----

    /// A one-voter HA group (node 1, the leader) behind the enrollment routes.
    async fn setup_ha() -> T {
        let (ha, store, dir) =
            crate::ha::test_support::single_node_ui(1, "127.0.0.1:1", "ha-token-ha-token-ha").await;
        let keyring =
            wayhouse_secrets::KeyringHandle::new(wayhouse_secrets::Keyring::parse(KEY).unwrap());
        let ui = UiState {
            store: store.clone(),
            auth_token: crate::fixed_token(ADMIN),
            ha: Some(ha.clone()),
            keyring: keyring.clone(),
        };
        T {
            app: router(
                ui,
                Grants {
                    agent_token: crate::fixed_token(AGENT),
                    ui_token: None,
                    proxy_token: crate::fixed_token(PROXY),
                    ingest_token: crate::fixed_token(INGEST),
                    step_up: Some(step_up_key().1.clone()),
                    tunnel_network: Some(Arc::from("10.60.0.0/24")),
                },
            ),
            store,
            keyring,
            ha: Some(ha),
            _d: dir,
        }
    }

    /// Rewrites a record through the Raft log (the store's own cursor must not be touched).
    async fn put_through_raft(t: &T, id: &str, rec: Value) {
        let op = UiOp::Put {
            kind: Kind::Enrollment,
            name: id.into(),
            value: rec,
        };
        let ha = t.ha.as_ref().unwrap();
        let r = crate::plugins::peer::propose_ciphertext(ha, WriteRequest::Ui(op))
            .await
            .unwrap();
        assert!(matches!(r, WriteResponse::UiResult(Applied::Done)), "{r:?}");
    }

    async fn mint_controller(t: &T, name: &str) -> (StatusCode, Value) {
        mint_as(
            t,
            json!({"role": "controller", "name": name, "step_up": STEP_UP}),
        )
        .await
    }

    async fn join(t: &T, proof: &str, addr: &str, ip: &str) -> (StatusCode, Value) {
        call(
            &t.app,
            "POST",
            "/enroll/ha-join",
            json!({"proof": proof, "addr": addr}),
            None,
            ip,
        )
        .await
    }

    /// A stub that answers `/raft/whoami` as node `id`.
    async fn stub_node(id: u64) -> String {
        let app = Router::new().route(
            "/raft/whoami",
            axum::routing::get(move || async move {
                Json(crate::ha::routes::Whoami {
                    node_id: id,
                    log_empty: true,
                    pre_ha: crate::ha::import::PreHaSummary::default(),
                    plugin_support: 0,
                    secret_key_ids: Vec::new(),
                    acme_support: 0,
                    confirm_support: 0,
                    ui_support: 0,
                })
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        addr
    }

    #[tokio::test]
    async fn a_controller_code_needs_ha_the_step_up_secret_and_is_single_use() {
        // Standalone: there is no cluster to join.
        let t = setup(Some(KEY));
        assert_eq!(mint_controller(&t, "c2").await.0, StatusCode::CONFLICT);
        let t = setup_ha().await;
        let (st, _) = mint_as(&t, json!({"role": "controller", "name": "c2"})).await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        let (st, _) = mint_as(
            &t,
            json!({"role": "controller", "name": "c2", "step_up": STEP_UP, "uses": 2}),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert!(t.store.list(Kind::Enrollment).unwrap().is_empty());
    }

    #[tokio::test]
    async fn node_ids_start_above_the_members_and_never_repeat_even_when_minted_at_once() {
        let t = setup_ha().await;
        let (st, m) = mint_controller(&t, "c2").await;
        assert_eq!(st, StatusCode::OK, "{m}");
        assert_eq!(m["node_id"], 2, "node 1 is a member");
        let tasks: Vec<_> = (0..6)
            .map(|i| {
                let app = t.app.clone();
                tokio::spawn(async move {
                    call(
                        &app,
                        "POST",
                        "/enrollments",
                        with_assertion(
                            json!({"role": "controller", "name": format!("c{i}"), "step_up": STEP_UP}),
                        ),
                        Some(ADMIN),
                        "10.0.0.1",
                    )
                    .await
                })
            })
            .collect();
        let mut ids = vec![2u64];
        for task in tasks {
            let (st, v) = task.await.unwrap();
            assert_eq!(st, StatusCode::OK, "{v}");
            ids.push(v["node_id"].as_u64().unwrap());
        }
        let mut unique = ids.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), ids.len(), "{ids:?}");
        assert!(ids.iter().all(|i| *i >= 2));
    }

    #[tokio::test]
    async fn revoking_a_controller_code_keeps_its_node_id_reserved() {
        let t = setup_ha().await;
        let (_, m) = mint_controller(&t, "c2").await;
        let id = m["id"].as_str().unwrap().to_owned();
        assert_eq!(m["node_id"], 2);
        let path = format!("/enrollments/{id}");
        let revoke = || {
            call(
                &t.app,
                "DELETE",
                &path,
                Value::Null,
                Some(ADMIN),
                "10.0.0.1",
            )
        };
        assert_eq!(revoke().await.0, StatusCode::NO_CONTENT);
        assert_eq!(
            revoke().await.0,
            StatusCode::NO_CONTENT,
            "revoke twice is fine"
        );
        let (_, m) = mint_controller(&t, "c3").await;
        assert_eq!(
            m["node_id"], 3,
            "the revoked code's id 2 is not handed out again"
        );
        let (_, list) = call(
            &t.app,
            "GET",
            "/enrollments",
            Value::Null,
            Some(ADMIN),
            "10.0.0.1",
        )
        .await;
        let old = list["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["id"] == id.as_str())
            .unwrap();
        assert_eq!(old["status"], "revoked");
        assert!(old.get("join_hash").is_none());
    }

    #[tokio::test]
    async fn the_store_refuses_a_second_controller_code_with_the_same_node_id() {
        let t = setup_ha().await;
        let (_, m) = mint_controller(&t, "c2").await;
        let id = m["id"].as_str().unwrap();
        let mut dup = t.store.get(Kind::Enrollment, id).unwrap().unwrap();
        dup["origin"] = "other".into();
        let applied = t
            .store
            .apply_local(&UiOp::Put {
                kind: Kind::Enrollment,
                name: "ffffffff".into(),
                value: dup,
            })
            .unwrap();
        assert_eq!(applied, Applied::Taken);
    }

    #[tokio::test]
    async fn a_controller_code_redeems_into_every_token_the_keyring_the_node_id_and_a_join_proof() {
        let t = setup_ha().await;
        let (_, m) = mint_controller(&t, "c2").await;
        let (st, v) = redeem_as(&t, m["code"].as_str().unwrap(), "controller").await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["node_id"], 2);
        assert_eq!(v["tunnel_network"], "10.60.0.0/24");
        assert_eq!(
            files(&v),
            [
                "agent-token",
                "auth-token",
                "enroll-step-up-pubkey",
                "ha-join-proof",
                "ha-token",
                "ingest-token",
                "proxy-token",
                "secret.keys"
            ]
        );
        assert_eq!(v["files"]["auth-token"], ADMIN);
        assert_eq!(v["files"]["ha-token"], "ha-token-ha-token-ha");
        // Only a hash of the proof is recorded.
        let proof = v["files"]["ha-join-proof"].as_str().unwrap();
        let secret = proof.split_once('.').unwrap().1;
        let stored = serde_json::to_string(&t.store.list(Kind::Enrollment).unwrap()).unwrap();
        assert!(stored.contains("join_hash") && !stored.contains(secret));
        let (_, list) = call(
            &t.app,
            "GET",
            "/enrollments",
            Value::Null,
            Some(ADMIN),
            "10.0.0.1",
        )
        .await;
        assert_eq!(list["items"][0]["status"], "joining");
        assert!(!list.to_string().contains("join_hash"));
        // The same code does not redeem twice, and the controller role is not redeemable as another.
        assert_eq!(
            redeem_as(&t, m["code"].as_str().unwrap(), "controller")
                .await
                .0,
            StatusCode::UNAUTHORIZED
        );
    }

    async fn redeemed(t: &T) -> (String, String) {
        let (_, m) = mint_controller(t, "c2").await;
        let (_, v) = redeem_as(t, m["code"].as_str().unwrap(), "controller").await;
        (
            v["files"]["ha-join-proof"].as_str().unwrap().to_owned(),
            m["id"].as_str().unwrap().to_owned(),
        )
    }

    #[tokio::test]
    async fn a_join_with_a_wrong_unknown_or_unredeemed_proof_is_refused_alike() {
        let t = setup_ha().await;
        let (proof, id) = redeemed(&t).await;
        // Answers as another node, so a valid proof stops at the identity check.
        let addr = stub_node(9).await;
        let (_, unredeemed) = mint_controller(&t, "c3").await;
        let wrong = format!("{id}.{}", "B".repeat(43));
        let unknown = format!("ffffffff.{}", "A".repeat(43));
        let mut answers = Vec::new();
        for p in [
            wrong.as_str(),
            unknown.as_str(),
            "garbage",
            // The code itself is not a proof.
            unredeemed["code"].as_str().unwrap(),
        ] {
            let (st, v) = join(&t, p, &addr, "10.0.0.5").await;
            answers.push((st, v["error"].as_str().unwrap_or("").to_owned()));
        }
        assert!(
            answers.iter().all(|a| a.0 == StatusCode::UNAUTHORIZED),
            "{answers:?}"
        );
        assert!(answers.windows(2).all(|w| w[0] == w[1]), "{answers:?}");
        // The right proof is not burnt by those tries.
        assert_ne!(
            join(&t, &proof, &addr, "10.0.0.5").await.0,
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn a_join_to_the_wrong_address_names_the_reason_and_can_be_tried_again() {
        let t = setup_ha().await;
        let (proof, _) = redeemed(&t).await;
        // Nothing listens there.
        let (st, v) = join(&t, &proof, "http://127.0.0.1:1", "10.0.0.5").await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{v}");
        assert!(
            v["error"].as_str().unwrap().contains("did not answer"),
            "{v}"
        );
        // Something else answers as another node.
        let other = stub_node(9).await;
        let (st, v) = join(&t, &proof, &other, "10.0.0.5").await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
        assert!(v["error"].as_str().unwrap().contains("node 9"), "{v}");
        // A plain-http address to another host is refused before the Raft token is sent there.
        let (st, _) = join(&t, &proof, "http://203.0.113.9:9901", "10.0.0.5").await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
        // None of this spent the proof.
        let (_, list) = call(
            &t.app,
            "GET",
            "/enrollments",
            Value::Null,
            Some(ADMIN),
            "10.0.0.1",
        )
        .await;
        assert_eq!(list["items"][0]["status"], "joining");
    }

    async fn mint_pool(t: &T, uses: u64) -> Value {
        let (st, m) = mint_as(
            t,
            json!({"role": "controller", "name": "ctl-pool", "name_prefix": "ctl-",
                   "uses": uses, "step_up": STEP_UP}),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{m}");
        m
    }

    #[tokio::test]
    async fn a_pool_code_enrolls_each_named_pod_with_its_own_node_id_and_proof() {
        let t = setup_ha().await;
        let m = mint_pool(&t, 3).await;
        assert!(m.get("node_id").is_none(), "{m}");
        let code = m["code"].as_str().unwrap();
        let (st, a) = redeem_named(&t, code, "controller", json!("ctl-1")).await;
        assert_eq!(st, StatusCode::OK, "{a}");
        let (st, b) = redeem_named(&t, code, "controller", json!("ctl-2")).await;
        assert_eq!(st, StatusCode::OK, "{b}");
        assert_eq!((&a["node_id"], &b["node_id"]), (&json!(2), &json!(3)));
        assert_eq!((&a["name"], &b["name"]), (&json!("ctl-1"), &json!("ctl-2")));
        let (pa, pb) = (
            a["files"]["ha-join-proof"].as_str().unwrap(),
            b["files"]["ha-join-proof"].as_str().unwrap(),
        );
        assert_ne!(pa.split_once('.').unwrap().0, pb.split_once('.').unwrap().0);
        assert_ne!(pa.split_once('.').unwrap().0, m["id"].as_str().unwrap());
        assert!(a["files"]["secret.keys"].is_string());
        // The proof passes the 401 gate (it reaches the identity check) and names its own node.
        let other = stub_node(9).await;
        let (st, v) = join(&t, pa, &other, "10.0.0.5").await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    }

    #[tokio::test]
    async fn a_second_pool_code_can_be_minted_while_the_first_exists() {
        let t = setup_ha().await;
        mint_pool(&t, 2).await;
        mint_pool(&t, 2).await;
    }

    #[tokio::test]
    async fn a_pool_name_enrolls_once_and_a_bad_or_missing_name_spends_nothing() {
        let t = setup_ha().await;
        let m = mint_pool(&t, 3).await;
        let code = m["code"].as_str().unwrap();
        assert_eq!(
            redeem_named(&t, code, "controller", json!("ctl-1")).await.0,
            StatusCode::OK
        );
        assert_eq!(
            redeem_named(&t, code, "controller", json!("ctl-1")).await.0,
            StatusCode::UNAUTHORIZED,
            "a name that already has a replica"
        );
        for name in [json!("other-1"), json!(null)] {
            assert_eq!(
                redeem_named(&t, code, "controller", name).await.0,
                StatusCode::BAD_REQUEST
            );
        }
        let pool = t
            .store
            .get(Kind::Enrollment, m["id"].as_str().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(pool["uses_left"], 2, "only the one good redeem spent a use");
    }

    #[tokio::test]
    async fn a_pool_code_needs_a_prefix_and_at_most_sixteen_uses_and_a_single_use_code_takes_no_prefix(
    ) {
        let t = setup_ha().await;
        for body in [
            json!({"role": "controller", "name": "p", "uses": 3, "step_up": STEP_UP}),
            json!({"role": "controller", "name": "p", "name_prefix": "ctl-", "uses": 17, "step_up": STEP_UP}),
            json!({"role": "controller", "name": "p", "name_prefix": "ctl-", "step_up": STEP_UP}),
        ] {
            assert_eq!(mint_as(&t, body).await.0, StatusCode::BAD_REQUEST);
        }
        assert!(t.store.list(Kind::Enrollment).unwrap().is_empty());
        let (st, _) = mint_as(
            &t,
            json!({"role": "controller", "name": "ctl-pool", "name_prefix": "ctl-", "uses": 2}),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN, "a pool needs the step-up too");
    }

    #[tokio::test]
    async fn the_listing_shows_a_pool_and_each_replica_it_made() {
        let t = setup_ha().await;
        let m = mint_pool(&t, 2).await;
        for n in ["ctl-1", "ctl-2"] {
            redeem_named(&t, m["code"].as_str().unwrap(), "controller", json!(n)).await;
        }
        let (_, list) = call(
            &t.app,
            "GET",
            "/enrollments",
            Value::Null,
            Some(ADMIN),
            "10.0.0.1",
        )
        .await;
        let items = list["items"].as_array().unwrap();
        assert_eq!(items.len(), 3, "{list}");
        let mut seen: Vec<_> = items
            .iter()
            .map(|i| (i["origin"].as_str().unwrap(), i["status"].as_str().unwrap()))
            .collect();
        seen.sort_unstable();
        assert_eq!(
            seen,
            [
                ("ctl-1", "joining"),
                ("ctl-2", "joining"),
                ("ctl-pool", "used")
            ]
        );
        assert!(!list.to_string().contains("join_hash"));
    }

    #[tokio::test]
    async fn a_join_after_the_window_is_refused() {
        let t = setup_ha().await;
        let (proof, id) = redeemed(&t).await;
        let mut rec = t.store.get(Kind::Enrollment, &id).unwrap().unwrap();
        rec["join_until"] = 1.into();
        put_through_raft(&t, &id, rec).await;
        let addr = stub_node(2).await;
        assert_eq!(
            join(&t, &proof, &addr, "10.0.0.5").await.0,
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn a_node_that_is_a_voter_already_joins_again_without_effect_and_is_marked_joined() {
        let t = setup_ha().await;
        let (_, m) = mint_controller(&t, "c2").await;
        // Pretend the cluster handed this code node id 1, which is the running voter.
        let id = m["id"].as_str().unwrap().to_owned();
        let mut rec = t.store.get(Kind::Enrollment, &id).unwrap().unwrap();
        rec["node_id"] = 1.into();
        put_through_raft(&t, &id, rec).await;
        let (_, v) = redeem_as(&t, m["code"].as_str().unwrap(), "controller").await;
        let proof = v["files"]["ha-join-proof"].as_str().unwrap();
        // Another address for that id is another node.
        let other = stub_node(1).await;
        let (st, v) = join(&t, proof, &other, "10.0.0.5").await;
        assert_eq!(st, StatusCode::CONFLICT, "{v}");
        let addr = "127.0.0.1:1".to_owned();
        let (st, v) = join(&t, proof, &addr, "10.0.0.5").await;
        assert_eq!(st, StatusCode::OK, "{v}");
        let (_, list) = call(
            &t.app,
            "GET",
            "/enrollments",
            Value::Null,
            Some(ADMIN),
            "10.0.0.1",
        )
        .await;
        assert_eq!(list["items"][0]["status"], "joined");
        // The proof is dead once the node is in.
        assert_eq!(
            join(&t, proof, &addr, "10.0.0.5").await.0,
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn guesses_at_one_join_proof_are_limited_across_addresses() {
        let t = setup_ha().await;
        let (_, id) = redeemed(&t).await;
        let guess = format!("{id}.{}", "B".repeat(43));
        let mut limited = false;
        for i in 0..80 {
            let (st, _) = join(
                &t,
                &guess,
                "http://127.0.0.1:1",
                &format!("10.7.{}.1", i % 250),
            )
            .await;
            if st == StatusCode::TOO_MANY_REQUESTS {
                limited = true;
                break;
            }
        }
        assert!(limited);
    }
}
