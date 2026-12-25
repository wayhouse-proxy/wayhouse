//! The plugin admin API: upload a module, approve its capabilities, manage installs.
//!
//! The flow mirrors sniffer installs: `POST /plugins/modules` stores the bytes and returns
//! what the module declares (the operator reads it); `POST /plugins` names a stored module
//! and the capability set the operator approves, compiles it through the host's bounded
//! pool, and only then records the install. Every route sits behind the admin bearer layer.
//!
//! Under HA ([`PluginsState::ha`]) the installs and state are the replicated ones. Reads
//! (`GET /plugins`, `GET /plugins/{id}`) answer from this replica. Writes are proposed
//! through Raft (a follower forwards them to the leader, like the other write routes),
//! and a module upload and an install, which need the module bytes, and a status read,
//! which needs the tick results, run on the leader: a follower forwards the whole request.
//! An upload lands on the leader, which pushes the module to a quorum of members before it
//! proposes the install ([`super::peer`]); the other replicas fetch what they miss.

// The error side is an axum `Response`, which is what these handlers return either way.
#![allow(clippy::result_large_err)]

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{middleware, Json, Router};
use serde::{Deserialize, Serialize};
use wayhouse_plugin_host::{inspect, Capabilities, CompilePool, PoolError, MAX_MODULE_BYTES};

use super::runner::Runner;
use super::secrets::{KeyringHandle, OpenError, SealError, Sealed};
use super::{
    valid_id, valid_name, Applied, InstallRecord, PluginStore, PluginStoreError, MAX_CONFIG_BYTES,
};
use crate::ha::client::{forward_to_current_leader, propose_write_as, ForwardHeaders};
use crate::ha::{HaHandle, PluginReject, WriteRequest, WriteResponse};

/// Runs a store call on the blocking pool: flushed writes and full scans must not occupy the
/// async workers (#270).
async fn blocking<T: Send + 'static>(
    st: &PluginsState,
    f: impl FnOnce(PluginStore) -> T + Send + 'static,
) -> T {
    let store = st.store.clone();
    tokio::task::spawn_blocking(move || f(store))
        .await
        .expect("the store task panicked")
}

#[derive(Clone)]
pub struct PluginsState {
    pub store: PluginStore,
    pub pool: Arc<CompilePool>,
    /// Source of `/plugins/{id}/status`.
    pub runner: Arc<Runner>,
    /// Bearer token every `/plugins*` request must present, or `None` to leave it open.
    pub auth_token: crate::Token,
    /// `Some` when the controller runs under HA: `store` is then the state machine's.
    pub ha: Option<Arc<HaHandle>>,
    /// The node's secret keyring (empty without a key).
    pub keyring: KeyringHandle,
}

type ApiError = Response;

pub(super) fn err(status: StatusCode, msg: impl std::fmt::Display) -> Response {
    (
        status,
        Json(serde_json::json!({ "error": msg.to_string() })),
    )
        .into_response()
}

/// The `409` for an edit that lost a race; the UI branches on `reason`.
fn stale_conflict() -> Response {
    (
        StatusCode::CONFLICT,
        Json(serde_json::json!({
            "reason": "stale",
            "error": "the install changed while you edited it; reload and try again",
        })),
    )
        .into_response()
}

/// The 400 for an `approved` that is not the set the options resolve to; the structured
/// `effective` lets a client re-send without parsing the message.
fn approved_mismatch(effective: &Capabilities) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(serde_json::json!({
            "error": format!(
                "approved must be exactly what the options resolve to: {}",
                serde_json::to_string(effective).expect("capabilities serialize")
            ),
            "effective": effective,
        })),
    )
        .into_response()
}

#[allow(clippy::needless_pass_by_value)] // `map_err` callback
pub(crate) fn internal(e: PluginStoreError) -> ApiError {
    tracing::error!(error = %e, "plugin store failure");
    err(StatusCode::INTERNAL_SERVER_ERROR, "plugin store failure")
}

impl PluginsState {
    /// Under HA, on a replica that is not the leader: the leader's answer to this request,
    /// forwarded as it came. `None` when this node should handle it itself.
    async fn to_leader(
        &self,
        method: Method,
        path: &str,
        headers: &HeaderMap,
        body: Bytes,
    ) -> Option<Response> {
        let ha = self.ha.as_ref()?;
        if ha.is_leader() {
            return None;
        }
        let forward = ForwardHeaders::from_headers(headers);
        if forward.forwarded {
            return Some(err(
                StatusCode::SERVICE_UNAVAILABLE,
                "the leader changed while the request was forwarded; retry shortly",
            ));
        }
        Some(forward_to_current_leader(ha, method, path, body, &forward).await)
    }
}

/// The OpenAPI paths of the plugin routes.
#[derive(utoipa::OpenApi)]
#[openapi(
    paths(
        upload_module, delete_upload, install, list, get_one, remove, status, enable, disable,
        put_suspended, put_config, enable_webhook, revoke_webhook, list_secrets, put_secret,
        delete_secret, rewrap_secrets, secret_keys, backend_health
    ),
    tags((name = "Plugins", description = "Install and operate WebAssembly plugins, their secrets and webhooks.")),
)]
pub(crate) struct PluginsDoc;

pub fn router(state: PluginsState) -> Router {
    // Component-facing: the proxies' stream of plugin routes.
    let component = wayhouse_http::protocol::gate(
        Router::new()
            .route("/plugin-routes/subscribe", get(super::routes::subscribe))
            .route(
                "/backend-health",
                post(backend_health).layer(DefaultBodyLimit::max(512 * 1024)),
            ),
        "controller",
    );
    Router::new()
        .merge(component)
        .route(
            "/plugins/modules",
            post(upload_module).layer(DefaultBodyLimit::max(MAX_MODULE_BYTES)),
        )
        .route("/plugins/modules/{sha256}", delete(delete_upload))
        .route("/plugins", post(install).get(list))
        .route("/plugins/{id}", get(get_one).delete(remove))
        .route("/plugins/{id}/status", get(status))
        .route(
            "/plugins/{id}/config",
            put(put_config).layer(DefaultBodyLimit::max(MAX_CONFIG_BYTES + 16 * 1024)),
        )
        .route(
            "/plugins/{id}/webhook",
            post(enable_webhook).delete(revoke_webhook),
        )
        .route("/plugins/{id}/suspended", put(put_suspended))
        .route("/plugins/{id}/enable", post(enable))
        .route("/plugins/{id}/disable", post(disable))
        .route("/plugins/{id}/secrets", get(list_secrets))
        .route(
            "/plugins/{id}/secrets/{slot}",
            put(put_secret)
                .delete(delete_secret)
                .layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route("/plugin-routes", get(super::routes::show))
        .route("/admin/plugins/secrets/rewrap", post(rewrap_secrets))
        .route("/admin/plugins/secrets/keys", get(secret_keys))
        .route_layer(middleware::from_fn_with_state(
            wayhouse_http::server::BearerAuth::maybe_rotating(state.auth_token.clone()),
            wayhouse_http::server::require_bearer,
        ))
        .with_state(state)
}

/// A proxy's view of its backends.
#[derive(Deserialize, utoipa::ToSchema)]
struct HealthReport {
    /// The proxy's name.
    #[schema(example = "edge-1")]
    proxy: String,
    /// `true`: this is the complete list. `false` (default): only the backends that changed.
    #[serde(default)]
    full: bool,
    /// The backends.
    backends: Vec<HealthItem>,
    /// What the proxy says about itself, so plugins with the `fleet_nodes` capability can
    /// see the node. Sent with every full report; an older proxy leaves it out.
    #[serde(default)]
    node: Option<NodeItem>,
}

/// A proxy's account of itself.
#[derive(Deserialize, utoipa::ToSchema)]
struct NodeItem {
    /// The node's instance name; operator tags are keyed by it.
    #[schema(example = "fra-1")]
    instance: String,
    /// Its region label.
    #[schema(example = "eu")]
    region: Option<String>,
    /// Its `key=value` labels.
    #[serde(default)]
    tags: std::collections::BTreeMap<String, String>,
    /// The public IP addresses players reach it on (at most 8), as the operator declared them.
    #[serde(default)]
    #[schema(value_type = Vec<String>, example = json!(["203.0.113.10"]))]
    public_addrs: Vec<std::net::IpAddr>,
    /// Whether it is ready to take traffic.
    ready: bool,
    /// Whether it has been drained.
    draining: bool,
}

/// One backend's health.
#[derive(Deserialize, utoipa::ToSchema)]
struct HealthItem {
    /// The backend, `ip:port`.
    #[schema(example = "10.0.0.7:25565")]
    addr: String,
    /// Whether it is up.
    up: bool,
}

/// `POST /backend-health`: a proxy's view of its backends (ABI 0.3). The leader keeps the
/// board, so a follower forwards.
#[utoipa::path(
    post, path = "/backend-health", tag = "Plugins",
    summary = "A proxy reports its backends' health",
    description = "A proxy tells the controller which of its backends are up, so plugins with the `backends` capability see `backend_health` events. \
`full: true` means the list is the complete view, otherwise it is a change. The leader keeps the board, so a follower forwards. \
Gated on the `x-wayhouse-protocol` header; at most 512 KiB.",
    request_body = HealthReport,
    responses(
        (status = 204, description = "Taken."),
        (status = 400, description = "A malformed report.", body = crate::openapi::ErrorBody),
        (status = 426, description = "The caller speaks an incompatible protocol major.", body = crate::openapi::ErrorBody),
    )
)]
async fn backend_health(
    State(st): State<PluginsState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(forwarded) = st
        .to_leader(Method::POST, "/backend-health", &headers, body.clone())
        .await
    {
        return forwarded;
    }
    let report: HealthReport = match wayhouse_http::json::from_body(&body) {
        Ok(r) => r,
        Err(e) => return err(StatusCode::BAD_REQUEST, format!("bad report: {e}")),
    };
    let items: Vec<(String, bool)> = report
        .backends
        .into_iter()
        .map(|i| (i.addr, i.up))
        .collect();
    let node = report.node.map(|n| super::node_board::NodeReport {
        instance: n.instance,
        region: n.region,
        tags: n.tags,
        public_addrs: n.public_addrs,
        ready: n.ready,
        draining: n.draining,
    });
    match st
        .runner
        .report_health(&report.proxy, report.full, &items, node)
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(why) => err(StatusCode::BAD_REQUEST, why),
    }
}

/// The `/plugins` routes of a controller that does not serve plugins: 501 with a reason.
pub fn disabled_router(reason: &'static str) -> Router {
    let refuse = move || async move { err(StatusCode::NOT_IMPLEMENTED, reason) };
    Router::new()
        .route("/plugin-routes", axum::routing::any(refuse))
        .route("/plugin-routes/subscribe", axum::routing::any(refuse))
        .route("/backend-health", axum::routing::any(refuse))
        .route("/plugins", axum::routing::any(refuse))
        .route("/plugins/{*rest}", axum::routing::any(refuse))
}

/// What an upload answers: what the module declares.
#[derive(Serialize, utoipa::ToSchema)]
struct UploadResponse {
    /// The module's SHA-256, lowercase hex: its identity for `POST /plugins`.
    #[schema(example = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08")]
    sha256: String,
    /// The module's size in bytes.
    size: usize,
    /// The plugin ABI version the module was built for.
    #[schema(example = "0.4")]
    abi: String,
    /// What the module asks for regardless of options. A module with option placeholders asks for
    /// more, which depends on the install's options (see `manifest`). The object has the keys
    /// `triggers`, `tick_interval_secs`, `log`, `state`, `http`, `secrets`, `routes`, `port_routes`
    /// and `backends`; the Manual's plugin pages describe each.
    #[schema(value_type = Object)]
    capabilities: Capabilities,
    /// The module's option manifest (its option names, types and defaults), or `null` when it has none.
    #[schema(value_type = Option<Object>)]
    manifest: Option<wayhouse_plugin_host::Manifest>,
}

/// One installed plugin.
#[derive(utoipa::ToSchema)]
#[allow(dead_code)] // documentation type: the real type is `InstallRecord`
struct InstallView {
    /// The random install id.
    #[schema(example = "3f9c1d0a7b2e4c58")]
    id: String,
    /// The install's name.
    #[schema(example = "dns-sync")]
    name: String,
    /// The module's SHA-256.
    sha256: String,
    /// The module's size in bytes.
    size: usize,
    /// The capability set the operator approved for this module (same shape as `capabilities` of an upload).
    #[schema(value_type = Object)]
    approved: serde_json::Value,
    /// The options handed to the plugin's `init`.
    #[schema(value_type = Object)]
    config: serde_json::Value,
    /// Whether triggers are delivered.
    enabled: bool,
    /// When it was installed, Unix seconds.
    created_at: u64,
    /// Who installed it (the console's user, or `plugins-file` when the plugins file declared it).
    created_by: Option<String>,
    /// Present while the webhook is enabled; only the token's hash is kept.
    #[schema(value_type = Option<Object>, example = json!({"token_hash": "e3b0c44298fc1c14..."}))]
    webhook: Option<serde_json::Value>,
    /// Capabilities switched off with `PUT /plugins/{id}/suspended`. Absent when none.
    suspended: Option<Vec<String>>,
    /// Only on `GET /plugins/{id}`: the module's option manifest, `null` without one.
    #[schema(value_type = Option<Object>)]
    manifest: Option<serde_json::Value>,
    /// Only on an install that succeeded with something to flag.
    warning: Option<String>,
}

/// The answer to a dry run.
#[derive(utoipa::ToSchema)]
#[allow(dead_code)] // documentation type: the real body is built inline in `install_inner`
struct DryRunAnswer {
    /// The capability set the options resolve to: the set to send as `approved`.
    #[schema(value_type = Object)]
    effective: serde_json::Value,
}

/// A `409` that names its reason.
#[derive(utoipa::ToSchema)]
#[allow(dead_code)] // documentation type: the real bodies are built inline
struct ManagedError {
    /// `managed_by_file`, `stale` or `needs_approval`.
    #[schema(example = "managed_by_file")]
    reason: String,
    /// What went wrong, in one sentence.
    error: String,
    /// `needs_approval` only: the approved set now.
    #[schema(value_type = Option<Object>)]
    approved: Option<serde_json::Value>,
    /// `needs_approval` only: the set the new options resolve to.
    #[schema(value_type = Option<Object>)]
    effective: Option<serde_json::Value>,
}

/// The answer to enabling a webhook.
#[derive(utoipa::ToSchema)]
#[allow(dead_code)] // documentation type: the real body is built inline
struct WebhookAnswer {
    /// The bearer token callers present. Shown only here.
    token: String,
    /// The path the webhook is served at on `--plugin-webhook-listen`.
    #[schema(example = "/plugins/3f9c1d0a7b2e4c58/hook")]
    path: String,
}

/// The secret slots of an install.
#[derive(utoipa::ToSchema)]
#[allow(dead_code)] // documentation type: the real body is built inline in `list_secrets`
struct SecretSlots {
    /// One entry per approved slot: `slot`, `set`, and for a slot that is set `key_id`, `updated_at` and whether this node can use it.
    #[schema(value_type = Vec<Object>, example = json!([{"slot": "API_KEY", "set": false}]))]
    secrets: Vec<serde_json::Value>,
}

/// The answer to setting a secret.
#[derive(utoipa::ToSchema)]
#[allow(dead_code)] // documentation type: the real body is built inline in `put_secret`
struct SecretSet {
    /// The slot.
    #[schema(example = "API_KEY")]
    slot: String,
    /// Always `true`.
    set: bool,
    /// The key the value is sealed under.
    key_id: String,
    /// When it was set, Unix seconds.
    updated_at: u64,
}

/// The answer to a re-wrap.
#[derive(utoipa::ToSchema)]
#[allow(dead_code)] // documentation type: the real body is built inline in `rewrap_secrets`
struct RewrapAnswer {
    /// How many secrets were sealed again.
    rewrapped: u64,
    /// `install/slot` names that changed while the re-wrap ran and were left as they are.
    skipped: Vec<String>,
    /// `install/slot` names this node could not open.
    unreadable: Vec<String>,
    /// The key id everything is sealed under now.
    active_key_id: String,
}

/// Which secret keys the nodes hold.
#[derive(utoipa::ToSchema)]
#[allow(dead_code)] // documentation type: the real body is built inline in `secret_keys`
struct SecretKeys {
    /// This node's key ids.
    key_ids: Vec<String>,
    /// The active key id, if there is one.
    active: Option<String>,
    /// Under HA, each member's key ids (or `{"error": ...}`) by node id; empty without HA.
    #[schema(value_type = Object)]
    nodes: serde_json::Value,
}

#[utoipa::path(
    post, path = "/plugins/modules", tag = "Plugins",
    summary = "Upload a plugin module",
    description = "Stores a WebAssembly plugin module (up to 8 MiB) and answers what it declares: its ABI, the capabilities it asks \
for and its option manifest. The module is not installed yet; install it with `POST /plugins` using the returned `sha256`. A \
module that no install uses is an orphan: there is a cap, and when it is full an upload answers `507` until you delete one \
(`DELETE /plugins/modules/{sha256}`) or install one. In an HA cluster a follower forwards the upload to the leader.",
    request_body(content = Vec<u8>, content_type = "application/octet-stream", description = "The `.wasm` module."),
    responses(
        (status = 201, description = "Stored.", body = UploadResponse),
        (status = 400, description = "Not a valid plugin module (not WebAssembly, no ABI or capabilities section, too large).", body = crate::openapi::ErrorBody),
        (status = 507, description = "Too many uploaded modules wait for an install.", body = crate::openapi::ErrorBody),
    )
)]
async fn upload_module(
    State(st): State<PluginsState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(forwarded) = st
        .to_leader(Method::POST, "/plugins/modules", &headers, body.clone())
        .await
    {
        return forwarded;
    }
    // Parsing an untrusted module is CPU work; keep it off the async workers.
    let module = body.clone();
    let info = match tokio::task::spawn_blocking(move || inspect(&module)).await {
        Ok(Ok(i)) => i,
        Ok(Err(e)) => return err(StatusCode::BAD_REQUEST, e),
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    match blocking(&st, {
        let (sha, body) = (info.sha256.clone(), body.clone());
        move |s| s.put_upload(&sha, &body, super::MAX_ORPHAN_BYTES)
    })
    .await
    {
        Ok(()) => {}
        Err(PluginStoreError::OrphansFull) => {
            return err(
                StatusCode::INSUFFICIENT_STORAGE,
                format!(
                    "{} MiB of uploaded modules are waiting for an install; install or delete \
                     them (DELETE /plugins/modules/<sha256> drops an unused one; a restart clears them all) and retry",
                    super::MAX_ORPHAN_BYTES >> 20
                ),
            )
        }
        Err(e) => return internal(e),
    }
    (
        StatusCode::CREATED,
        Json(UploadResponse {
            sha256: info.sha256,
            size: body.len(),
            abi: info.abi.to_string(),
            capabilities: info.caps,
            manifest: info.manifest,
        }),
    )
        .into_response()
}

/// `DELETE /plugins/modules/{sha256}`: drops an uploaded module no install uses, the way out
/// of a full orphan cap (`507` on upload).
#[utoipa::path(
    delete, path = "/plugins/modules/{sha256}", tag = "Plugins",
    summary = "Delete an uploaded module",
    description = "Drops an uploaded module that no install uses: the way out of a full orphan cap.",
    params(("sha256" = String, Path, description = "The module's SHA-256, lowercase hex.", example = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08")),
    responses(
        (status = 204, description = "Deleted."),
        (status = 400, description = "Not a SHA-256 digest.", body = crate::openapi::ErrorBody),
        (status = 404, description = "No such uploaded module.", body = crate::openapi::ErrorBody),
        (status = 409, description = "An install uses it.", body = crate::openapi::ErrorBody),
    )
)]
async fn delete_upload(
    State(st): State<PluginsState>,
    headers: HeaderMap,
    Path(sha256): Path<String>,
) -> Response {
    if !super::is_sha256(&sha256) {
        return err(StatusCode::BAD_REQUEST, "not a sha256 digest");
    }
    if let Some(forwarded) = st
        .to_leader(
            Method::DELETE,
            &format!("/plugins/modules/{sha256}"),
            &headers,
            Bytes::new(),
        )
        .await
    {
        return forwarded;
    }
    match blocking(&st, move |s| s.delete_upload(&sha256)).await {
        Ok(super::UploadDelete::Deleted) => StatusCode::NO_CONTENT.into_response(),
        Ok(super::UploadDelete::NotFound) => err(StatusCode::NOT_FOUND, "no such uploaded module"),
        Ok(super::UploadDelete::InUse) => err(
            StatusCode::CONFLICT,
            "an install uses this module; remove the install instead",
        ),
        Err(e) => internal(e),
    }
}

/// The body of `POST /plugins`.
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct InstallRequest {
    /// A name for the install.
    #[schema(example = "dns-sync")]
    name: String,
    /// The uploaded module's SHA-256.
    #[schema(example = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08")]
    sha256: String,
    /// What the operator approves; the module's declaration, resolved against `config`, must be within it.
    #[schema(value_type = Object, example = json!({"log": true}))]
    approved: Capabilities,
    /// The plugin's options (up to 64 KiB of JSON). Default `{}`.
    #[serde(default)]
    #[schema(value_type = Object)]
    config: serde_json::Value,
    /// Whether to start delivering triggers. Default `true`.
    #[serde(default = "yes")]
    enabled: bool,
    /// Checks the module and options and answers `{"effective": ...}` (the set to approve)
    /// without installing anything.
    #[serde(default)]
    dry_run: bool,
}

/// An install the plugins file created is edited in the file, not through the API: a
/// change made here would be undone by the next reconcile. Only the reconciler's own
/// calls (its actor) pass. Secrets, the webhook and suspending stay open.
async fn managed_refusal(st: &PluginsState, headers: &HeaderMap, id: &str) -> Option<Response> {
    if super::declared::is_file_caller(headers) {
        return None;
    }
    let record = blocking(st, {
        let id = id.to_string();
        move |s| s.get(&id)
    })
    .await
    .ok()
    .flatten()?;
    (record.created_by.as_deref() == Some(super::declared::FILE_ACTOR)).then(|| {
        (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "reason": "managed_by_file",
                "error": "this install is managed by the plugins file: change it there",
            })),
        )
            .into_response()
    })
}

fn yes() -> bool {
    true
}

pub(super) fn actor(headers: &HeaderMap) -> Option<String> {
    if super::declared::is_file_caller(headers) {
        return Some(super::declared::FILE_ACTOR.to_string());
    }
    headers
        .get("x-actor")
        .and_then(|v| v.to_str().ok())
        // The file's name belongs to the reconciler: nobody can claim ownership with it.
        .map(|s| {
            if s == super::declared::FILE_ACTOR {
                format!("api:{s}")
            } else {
                s.chars().take(128).collect()
            }
        })
}

fn pool_error(e: PoolError) -> ApiError {
    match e {
        PoolError::Module(m) => err(StatusCode::UNPROCESSABLE_ENTITY, m),
        PoolError::WorkerGone => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "a plugin compile worker died; check the controller log",
        ),
        PoolError::Busy | PoolError::TimedOut => err(
            StatusCode::SERVICE_UNAVAILABLE,
            "the plugin compiler is busy, retry shortly",
        ),
    }
}

#[utoipa::path(
    post, path = "/plugins", tag = "Plugins",
    summary = "Install a plugin",
    description = "Installs an uploaded module under the capabilities you approve. The module's declaration, resolved against \
your `config`, must be within `approved`. With `dry_run` nothing is installed and the answer is `{\"effective\": ...}`, \
the capability set to approve for those options. The install is recorded even when something about it needs your attention: \
the answer then carries a `warning` beside the record. A plugin declared in the plugins file is managed there and cannot be \
changed through this API (`409` with `reason: managed_by_file`). In an HA cluster a follower forwards the request to the leader.",
    request_body = InstallRequest,
    responses(
        (status = 201, description = "Installed. The install record, with an optional `warning`.", body = InstallView),
        (status = 200, description = "A dry run: the capability set the options resolve to.", body = DryRunAnswer),
        (status = 400, description = "A malformed body or config, or `approved` is not exactly the capability set the options resolve to (the body then carries `effective`).", body = crate::openapi::ErrorBody),
        (status = 404, description = "The module was never uploaded.", body = crate::openapi::ErrorBody),
        (status = 409, description = "The module's bytes are missing, or an install with that id exists.", body = crate::openapi::ErrorBody),
        (status = 422, description = "The module or its options are invalid, or the module asks for more than `approved`.", body = crate::openapi::ErrorBody),
        (status = 503, description = "The compile pool is busy or the plugin service is not ready; retry.", body = crate::openapi::ErrorBody),
    )
)]
async fn install(State(st): State<PluginsState>, headers: HeaderMap, body: Bytes) -> Response {
    match install_inner(&st, &headers, body).await {
        Ok(r) | Err(r) => r,
    }
}

/// `Err` carries an error answer or a forwarded one; both are just the response.
pub(super) async fn install_inner(
    st: &PluginsState,
    headers: &HeaderMap,
    body: Bytes,
) -> Result<Response, Response> {
    if let Some(forwarded) = st
        .to_leader(Method::POST, "/plugins", headers, body.clone())
        .await
    {
        return Err(forwarded);
    }
    let req: InstallRequest = wayhouse_http::json::from_body(&body).map_err(|e| {
        err(
            if e.is_data() {
                StatusCode::UNPROCESSABLE_ENTITY
            } else {
                StatusCode::BAD_REQUEST
            },
            e,
        )
    })?;
    if !valid_name(&req.name) {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "name must be 1 to 64 characters of a-z, 0-9 and '-', not starting with '-'",
        ));
    }
    let config = if req.config.is_null() {
        serde_json::json!({})
    } else {
        req.config
    };
    if serde_json::to_vec(&config).map_or(true, |b| b.len() > MAX_CONFIG_BYTES) {
        return Err(err(
            StatusCode::BAD_REQUEST,
            format!("config is over {MAX_CONFIG_BYTES} bytes"),
        ));
    }
    // The approved set goes through the same validation as a declared one.
    let approved_json = serde_json::to_vec(&req.approved).expect("capabilities serialize");
    let approved = Capabilities::parse(&approved_json)
        .map_err(|e| err(StatusCode::BAD_REQUEST, format!("approved: {e}")))?;
    let sha = req.sha256.clone();
    let Some(bytes) = blocking(st, move |s| s.get_blob(&sha))
        .await
        .map_err(internal)?
    else {
        return Err(err(
            StatusCode::NOT_FOUND,
            "no uploaded module with that sha256; POST /plugins/modules first",
        ));
    };
    let size = bytes.len();
    // A module with a manifest has its options checked, and one with bound capabilities is
    // approved as the concrete set the options resolve to, no more and no less.
    let info = inspect(&bytes).map_err(|e| err(StatusCode::UNPROCESSABLE_ENTITY, e))?;
    let effective = info
        .effective_caps(&config)
        .map_err(|e| err(StatusCode::UNPROCESSABLE_ENTITY, e))?;
    if req.dry_run {
        return Ok(Json(serde_json::json!({ "effective": effective })).into_response());
    }
    if info.declared.has_placeholders() && approved != effective {
        return Err(approved_mismatch(&effective));
    }
    if let Some(ha) = &st.ha {
        // Before the compile: a refusal costs the operator nothing.
        super::peer::check_support(ha)
            .await
            .map_err(|e| err(StatusCode::SERVICE_UNAVAILABLE, e))?;
    }
    let for_peers = st.ha.is_some().then(|| Bytes::from(bytes.clone()));
    let module = for_peers.clone();
    let pool = st.pool.clone();
    let (approved_for_load, config_for_load) = (approved.clone(), config.clone());
    tokio::task::spawn_blocking(move || {
        pool.load_with_config(bytes, approved_for_load, config_for_load)
    })
    .await
    .map_err(|_| err(StatusCode::INTERNAL_SERVER_ERROR, "compile task failed"))?
    .map_err(pool_error)?;
    let record = InstallRecord {
        id: format!("{:016x}", rand::random::<u64>()),
        name: req.name,
        sha256: req.sha256,
        size,
        approved,
        config,
        enabled: req.enabled,
        created_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs()),
        created_by: actor(headers),
        webhook: None,
        suspended: std::collections::BTreeSet::default(),
    };
    // Every replica checks this again when it applies the entry; checking here is what
    // gives the operator the reason.
    record
        .validate()
        .map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
    if let (Some(ha), Some(bytes), Some(module)) = (&st.ha, for_peers, module) {
        // The record is committed only once a quorum holds the module, so an install
        // cannot be stranded on a node that dies right after the upload.
        super::peer::replicate_to_quorum(ha, &record.sha256, bytes)
            .await
            .map_err(|e| err(StatusCode::SERVICE_UNAVAILABLE, e))?;
        // Proposed here and not forwarded: this request already ran on the leader, and a
        // second hop to a newer leader would not have the module checked or the upload.
        return match ha
            .raft
            .client_write(WriteRequest::PluginInstall(record.clone()))
            .await
        {
            Ok(done) => Ok(match done.data {
                WriteResponse::PluginApplied(_) => {
                    // The install is recorded: answering an error here would invite a
                    // retry that records it a second time.
                    let warning = restore_blob_after_commit(&st.store, ha, &record.sha256, module)
                        .await
                        .err();
                    created_with_warning(&record, warning.as_deref())
                }
                other => unexpected(&other),
            }),
            Err(e) => {
                tracing::warn!(error = %e, "could not propose a plugin install");
                Err(err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "leadership changed while the install was running; retry shortly",
                ))
            }
        };
    }
    blocking(st, {
        let record = record.clone();
        move |s| s.create(&record)
    })
    .await
    .map_err(|e| match e {
        PluginStoreError::BlobMissing => err(
            StatusCode::CONFLICT,
            "the module was removed while installing; upload it again",
        ),
        PluginStoreError::Exists => err(
            StatusCode::CONFLICT,
            "that install id is taken; retry the install",
        ),
        e => internal(e),
    })?;
    Ok((StatusCode::CREATED, Json(record)).into_response())
}

/// A delete of the last other install using this module can apply between the leader's
/// blob check and this install's entry, removing the blob on every replica (the quorum
/// copies included). Once the install is committed, put the module back and push it again
/// so the record is never left without its bytes. `Err` carries the answer for an operator
/// whose install is recorded but whose module could not be stored again.
async fn restore_blob_after_commit(
    store: &super::PluginStore,
    ha: &crate::ha::HaHandle,
    sha256: &str,
    module: Bytes,
) -> Result<(), String> {
    const AGAIN: &str = "the install is recorded, but its module could not be stored; \
                         upload the module again";
    match store.get_blob(sha256) {
        Ok(Some(_)) => return Ok(()),
        Ok(None) => {}
        Err(e) => {
            tracing::warn!(error = %e, "could not check a plugin module after its install");
            return Err(AGAIN.into());
        }
    }
    tracing::warn!(
        sha256,
        "a concurrent delete removed the module of a new install; storing it again"
    );
    if let Err(e) = store.put_blob(sha256, &module) {
        tracing::warn!(error = %e, "could not store a plugin module again");
        return Err(AGAIN.into());
    }
    if let Err(why) = super::peer::replicate_to_quorum(ha, sha256, module).await {
        tracing::warn!(%why, "could not push a restored plugin module to the other replicas");
    }
    Ok(())
}

/// `201` with the install record and, when something about it needs the operator's attention
/// (the install is recorded, so this is not an error), a `warning` field beside it.
fn created_with_warning(record: &InstallRecord, warning: Option<&str>) -> Response {
    let mut body = serde_json::to_value(record).unwrap_or_default();
    if let (Some(warning), Some(map)) = (warning, body.as_object_mut()) {
        map.insert("warning".into(), warning.into());
    }
    (StatusCode::CREATED, Json(body)).into_response()
}

/// The status and body of a plugin entry the state machine refused or answered oddly.
fn unexpected(resp: &WriteResponse) -> Response {
    match resp {
        WriteResponse::PluginRejected(PluginReject::NoSuchInstall) => {
            err(StatusCode::NOT_FOUND, "no such install")
        }
        WriteResponse::PluginRejected(PluginReject::Exists) => {
            err(StatusCode::CONFLICT, "an install with that id exists")
        }
        WriteResponse::PluginRejected(PluginReject::Invalid) => {
            err(StatusCode::BAD_REQUEST, "the plugin entry is malformed")
        }
        other => {
            tracing::error!(?other, "unexpected raft response to a plugin write");
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "unexpected raft response to a plugin write",
            )
        }
    }
}

#[utoipa::path(
    get, path = "/plugins", tag = "Plugins",
    summary = "List installs",
    description = "Every installed plugin.",
    responses((status = 200, description = "The installs.", body = Vec<InstallView>))
)]
async fn list(State(st): State<PluginsState>) -> Result<Json<Vec<InstallRecord>>, ApiError> {
    Ok(Json(blocking(&st, |s| s.list()).await.map_err(internal)?))
}

/// The install plus its module's manifest (`null` without one), so a client can render the
/// options form without keeping the upload response around.
#[utoipa::path(
    get, path = "/plugins/{id}", tag = "Plugins",
    summary = "Read one install",
    description = "The install plus its module's manifest (`null` without one), so a client can render the options form without keeping the upload answer around.",
    params(("id" = String, Path, description = "The install id.", example = "3f9c1d0a7b2e4c58")),
    responses(
        (status = 200, description = "The install and its manifest.", body = InstallView),
        (status = 404, description = "No such install.", body = crate::openapi::ErrorBody),
    )
)]
async fn get_one(
    State(st): State<PluginsState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let record = blocking(&st, {
        let id = id.clone();
        move |s| s.get(&id)
    })
    .await
    .map_err(internal)?
    .ok_or_else(|| err(StatusCode::NOT_FOUND, "no such install"))?;
    let sha = record.sha256.clone();
    let manifest = match blocking(&st, move |s| s.get_blob(&sha))
        .await
        .map_err(internal)?
    {
        Some(bytes) => inspect(&bytes).ok().and_then(|i| i.manifest),
        None => None,
    };
    let mut out = serde_json::to_value(&record).expect("install record serializes");
    out["manifest"] = serde_json::to_value(manifest).expect("manifest serializes");
    Ok(Json(out))
}

/// What the install's ticks have done (empty before the first one). Under HA only the
/// leader ticks, so a follower forwards the read.
#[utoipa::path(
    get, path = "/plugins/{id}/status", tag = "Plugins",
    summary = "What an install's ticks have done",
    description = "The runner's own status of the install: its last runs and their outcome (empty before the first tick). In an HA cluster only the leader ticks, so a follower forwards the read.",
    params(("id" = String, Path, description = "The install id.", example = "3f9c1d0a7b2e4c58")),
    responses(
        (status = 200, description = "The status, a JSON object.", body = serde_json::Value),
        (status = 404, description = "No such install.", body = crate::openapi::ErrorBody),
    )
)]
async fn status(
    State(st): State<PluginsState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !valid_id(&id) {
        return err(StatusCode::NOT_FOUND, "no such install");
    }
    let path = format!("/plugins/{id}/status");
    if let Some(forwarded) = st
        .to_leader(Method::GET, &path, &headers, Bytes::new())
        .await
    {
        return forwarded;
    }
    match blocking(&st, {
        let id = id.clone();
        move |s| s.get(&id)
    })
    .await
    {
        Err(e) => internal(e),
        Ok(None) => err(StatusCode::NOT_FOUND, "no such install"),
        Ok(Some(_)) => Json(st.runner.status(&id).unwrap_or_default()).into_response(),
    }
}

pub(super) async fn set_enabled(
    st: &PluginsState,
    headers: &HeaderMap,
    id: String,
    enabled: bool,
) -> Response {
    if !valid_id(&id) {
        return err(StatusCode::NOT_FOUND, "no such install");
    }
    if let Some(refused) = managed_refusal(st, headers, &id).await {
        return refused;
    }
    if let Some(ha) = &st.ha {
        let path = format!(
            "/plugins/{id}/{}",
            if enabled { "enable" } else { "disable" }
        );
        let (store, read_id) = (st.store.clone(), id.clone());
        return propose_write_as(
            ha,
            WriteRequest::PluginSetEnabled { id, enabled },
            Method::POST,
            &path,
            String::new(),
            &ForwardHeaders::from_headers(headers),
            move |resp| match resp {
                WriteResponse::PluginApplied(_) => match store.get(&read_id) {
                    Ok(Some(record)) => Json(record).into_response(),
                    Ok(None) => err(StatusCode::NOT_FOUND, "no such install"),
                    Err(e) => internal(e),
                },
                other => unexpected(&other),
            },
        )
        .await;
    }
    match blocking(st, {
        let id = id.clone();
        move |s| s.set_enabled(&id, enabled)
    })
    .await
    {
        Ok(Some(record)) => Json(record).into_response(),
        Ok(None) => err(StatusCode::NOT_FOUND, "no such install"),
        Err(e) => internal(e),
    }
}

#[utoipa::path(
    post, path = "/plugins/{id}/enable", tag = "Plugins",
    summary = "Enable an install",
    description = "Starts delivering triggers to the plugin. The approval is untouched.",
    params(("id" = String, Path, description = "The install id.", example = "3f9c1d0a7b2e4c58")),
    responses(
        (status = 200, description = "The updated install.", body = InstallView),
        (status = 404, description = "No such install.", body = crate::openapi::ErrorBody),
        (status = 409, description = "The install is managed by the plugins file.", body = ManagedError),
    )
)]
async fn enable(
    State(st): State<PluginsState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    set_enabled(&st, &headers, id, true).await
}

#[utoipa::path(
    post, path = "/plugins/{id}/disable", tag = "Plugins",
    summary = "Disable an install",
    description = "Stops delivering triggers to the plugin. Its record, state and approval stay.",
    params(("id" = String, Path, description = "The install id.", example = "3f9c1d0a7b2e4c58")),
    responses(
        (status = 200, description = "The updated install.", body = InstallView),
        (status = 404, description = "No such install.", body = crate::openapi::ErrorBody),
        (status = 409, description = "The install is managed by the plugins file.", body = ManagedError),
    )
)]
async fn disable(
    State(st): State<PluginsState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    set_enabled(&st, &headers, id, false).await
}

/// The body of `PUT /plugins/{id}/suspended`.
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct SuspendedRequest {
    /// The whole set of switched-off capabilities; empty resumes. Names from `SUSPENDABLE`.
    suspended: std::collections::BTreeSet<String>,
}

/// Switches capabilities of an install off or on again without touching its approval, so
/// resuming needs no new approval. The runner applies the set before its next call.
#[utoipa::path(
    put, path = "/plugins/{id}/suspended", tag = "Plugins",
    summary = "Switch capabilities off or on",
    description = "Sets the whole set of capabilities that are switched off, without touching the approval, so resuming needs no new \
approval. Names come from `log`, `state`, `http`, `routes`, `port_routes`, `backends` and `fleet_nodes`; an empty set resumes everything. The \
runner applies the set before its next call. Unlike other changes, suspending is allowed on an install the plugins file manages.",
    params(("id" = String, Path, description = "The install id.", example = "3f9c1d0a7b2e4c58")),
    request_body = SuspendedRequest,
    responses(
        (status = 200, description = "The updated install.", body = InstallView),
        (status = 400, description = "A name that cannot be suspended.", body = crate::openapi::ErrorBody),
        (status = 404, description = "No such install.", body = crate::openapi::ErrorBody),
        (status = 409, description = "A cluster member runs a build that cannot apply it yet.", body = crate::openapi::ErrorBody),
    )
)]
async fn put_suspended(
    State(st): State<PluginsState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<SuspendedRequest>,
) -> Response {
    if !valid_id(&id) {
        return err(StatusCode::NOT_FOUND, "no such install");
    }
    let applied = if let Some(ha) = &st.ha {
        if let Err(why) = super::peer::check_support(ha).await {
            return err(StatusCode::CONFLICT, why);
        }
        let path = format!("/plugins/{id}/suspended");
        let body = serde_json::json!({ "suspended": &req.suspended }).to_string();
        let (store, read_id) = (st.store.clone(), id.clone());
        return propose_write_as(
            ha,
            WriteRequest::PluginSetSuspended {
                id,
                suspended: req.suspended,
            },
            Method::PUT,
            &path,
            body,
            &ForwardHeaders::from_headers(&headers),
            move |resp| match resp {
                WriteResponse::PluginApplied(_) => match store.get(&read_id) {
                    Ok(Some(record)) => Json(record).into_response(),
                    Ok(None) => err(StatusCode::NOT_FOUND, "no such install"),
                    Err(e) => internal(e),
                },
                WriteResponse::PluginRejected(PluginReject::Invalid) => err(
                    StatusCode::BAD_REQUEST,
                    "a name is not a suspendable capability",
                ),
                other => unexpected(&other),
            },
        )
        .await;
    } else {
        let suspended = req.suspended.clone();
        blocking(&st, {
            let id = id.clone();
            move |s| s.set_suspended(&id, &suspended)
        })
        .await
    };
    match applied {
        Ok(Applied::Done(_)) => {
            tracing::info!(
                target: "wayhouse_controller::plugins::audit",
                what = "suspended set", install = %id, suspended = ?req.suspended,
                actor = ?actor(&headers).as_deref().unwrap_or("-"),
                "plugin capabilities suspended or resumed"
            );
            match blocking(&st, {
                let id = id.clone();
                move |s| s.get(&id)
            })
            .await
            {
                Ok(Some(record)) => Json(record).into_response(),
                Ok(None) => err(StatusCode::NOT_FOUND, "no such install"),
                Err(e) => internal(e),
            }
        }
        Ok(Applied::NoSuchInstall) => err(StatusCode::NOT_FOUND, "no such install"),
        Ok(Applied::Invalid(why)) => err(StatusCode::BAD_REQUEST, why),
        Ok(_) => err(StatusCode::BAD_REQUEST, "the change was refused"),
        Err(e) => internal(e),
    }
}

/// The body of `PUT /plugins/{id}/config`.
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct ConfigRequest {
    /// The new options.
    #[schema(value_type = Object)]
    config: serde_json::Value,
    /// Required when the new config changes what the options resolve to, and then exactly
    /// that set; otherwise absent or equal to the current one.
    #[schema(value_type = Option<Object>)]
    approved: Option<Capabilities>,
}

/// Replaces an install's config. A module whose options are bound to capabilities is
/// approved as the set the options resolve to, so an edit that moves that set is refused
/// with both sets (`409`) until the same call carries the new one as `approved`.
#[utoipa::path(
    put, path = "/plugins/{id}/config", tag = "Plugins",
    summary = "Replace an install's config",
    description = "Replaces the options handed to the plugin's `init`. For a module whose options are bound to capabilities, the approval is the set \
the options resolve to: an edit that moves that set is refused with `409` and `reason: needs_approval` (the body carries both \
sets) until the same call sends the new set as `approved`. A `409` with `reason: stale` means the install changed while you edited it.",
    params(("id" = String, Path, description = "The install id.", example = "3f9c1d0a7b2e4c58")),
    request_body = ConfigRequest,
    responses(
        (status = 200, description = "The updated install.", body = InstallView),
        (status = 400, description = "A malformed body or config, or an `approved` that is not the set the options resolve to.", body = crate::openapi::ErrorBody),
        (status = 404, description = "No such install.", body = crate::openapi::ErrorBody),
        (status = 409, description = "`needs_approval`, `stale`, or `managed_by_file`.", body = ManagedError),
        (status = 422, description = "The options are invalid for the module.", body = crate::openapi::ErrorBody),
        (status = 503, description = "The compile pool is busy or the module is missing; retry.", body = crate::openapi::ErrorBody),
    )
)]
async fn put_config(
    State(st): State<PluginsState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    if !valid_id(&id) {
        return err(StatusCode::NOT_FOUND, "no such install");
    }
    if let Some(refused) = managed_refusal(&st, &headers, &id).await {
        return refused;
    }
    match put_config_inner(&st, &headers, &id, body).await {
        Ok(r) | Err(r) => r,
    }
}

pub(super) async fn put_config_inner(
    st: &PluginsState,
    headers: &HeaderMap,
    id: &str,
    body: Bytes,
) -> Result<Response, Response> {
    if let Some(forwarded) = st
        .to_leader(
            Method::PUT,
            &format!("/plugins/{id}/config"),
            headers,
            body.clone(),
        )
        .await
    {
        return Err(forwarded);
    }
    let req: ConfigRequest = wayhouse_http::json::from_body(&body).map_err(|e| {
        err(
            if e.is_data() {
                StatusCode::UNPROCESSABLE_ENTITY
            } else {
                StatusCode::BAD_REQUEST
            },
            e,
        )
    })?;
    let config = if req.config.is_null() {
        serde_json::json!({})
    } else {
        req.config
    };
    if serde_json::to_vec(&config).map_or(true, |b| b.len() > MAX_CONFIG_BYTES) {
        return Err(err(
            StatusCode::BAD_REQUEST,
            format!("config is over {MAX_CONFIG_BYTES} bytes"),
        ));
    }
    let record = blocking(st, {
        let id = id.to_string();
        move |s| s.get(&id)
    })
    .await
    .map_err(internal)?
    .ok_or_else(|| err(StatusCode::NOT_FOUND, "no such install"))?;
    let sha = record.sha256.clone();
    let Some(bytes) = blocking(st, move |s| s.get_blob(&sha))
        .await
        .map_err(internal)?
    else {
        return Err(err(
            StatusCode::SERVICE_UNAVAILABLE,
            "the module for this install is not stored on this node",
        ));
    };
    let info = inspect(&bytes).map_err(|e| err(StatusCode::UNPROCESSABLE_ENTITY, e))?;
    let effective = info
        .effective_caps(&config)
        .map_err(|e| err(StatusCode::UNPROCESSABLE_ENTITY, e))?;
    let approved = if info.declared.has_placeholders() {
        match &req.approved {
            Some(given) if *given != effective => return Err(approved_mismatch(&effective)),
            None if effective != record.approved => {
                return Err((
                    StatusCode::CONFLICT,
                    Json(serde_json::json!({
                        "reason": "needs_approval",
                        "error": "the new options change the approved capabilities; send them as `approved` to confirm",
                        "approved": record.approved,
                        "effective": effective,
                    })),
                )
                    .into_response())
            }
            _ => effective,
        }
    } else if req.approved.as_ref().is_some_and(|a| *a != record.approved) {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "this module has no bound options: its approval cannot change",
        ));
    } else {
        record.approved.clone()
    };
    // Refused here with its reason: under HA a replica's refusal travels back without one.
    let mut next = record.clone();
    next.config = config.clone();
    next.approved = approved.clone();
    next.validate()
        .map_err(|why| err(StatusCode::BAD_REQUEST, why))?;
    if let Some(ha) = &st.ha {
        super::peer::check_support(ha)
            .await
            .map_err(|e| err(StatusCode::SERVICE_UNAVAILABLE, e))?;
    }
    let pool = st.pool.clone();
    let (approved_for_load, config_for_load) = (approved.clone(), config.clone());
    tokio::task::spawn_blocking(move || {
        pool.load_with_config(bytes, approved_for_load, config_for_load)
    })
    .await
    .map_err(|_| err(StatusCode::INTERNAL_SERVER_ERROR, "compile task failed"))?
    .map_err(pool_error)?;
    let changed = approved != record.approved;
    let applied = match &st.ha {
        // Proposed here, not forwarded: this request already ran on the leader, which
        // holds the module the new options were checked against.
        Some(ha) => match ha
            .raft
            .client_write(WriteRequest::PluginSetConfig {
                id: id.to_string(),
                config,
                expected_approved: record.approved,
                approved,
            })
            .await
        {
            Ok(done) => match done.data {
                WriteResponse::PluginApplied(_) => Applied::Done(None),
                WriteResponse::PluginRejected(PluginReject::NoSuchInstall) => {
                    Applied::NoSuchInstall
                }
                WriteResponse::PluginRejected(PluginReject::Stale) => Applied::Stale,
                WriteResponse::PluginRejected(_) => Applied::Invalid(String::new()),
                other => return Err(unexpected(&other)),
            },
            Err(e) => {
                tracing::warn!(error = %e, "could not propose a plugin config change");
                return Err(err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "leadership changed while the config was saved; retry shortly",
                ));
            }
        },
        None => blocking(st, {
            let (id, config, current, approved) = (
                id.to_string(),
                config.clone(),
                record.approved.clone(),
                approved.clone(),
            );
            move |s| s.set_config(&id, &config, &current, &approved)
        })
        .await
        .map_err(internal)?,
    };
    match applied {
        Applied::Done(_) => {
            tracing::info!(
                target: "wayhouse_controller::plugins::audit",
                what = "config changed", install = %id, approval_changed = changed,
                actor = ?actor(headers).as_deref().unwrap_or("-"), "plugin config changed"
            );
            match blocking(st, {
                let id = id.to_string();
                move |s| s.get(&id)
            })
            .await
            {
                Ok(Some(updated)) => Ok(Json(updated).into_response()),
                Ok(None) => Err(err(StatusCode::NOT_FOUND, "no such install")),
                Err(e) => Err(internal(e)),
            }
        }
        Applied::NoSuchInstall => Err(err(StatusCode::NOT_FOUND, "no such install")),
        Applied::Stale => Err(stale_conflict()),
        Applied::Invalid(why) if !why.is_empty() => Err(err(StatusCode::BAD_REQUEST, why)),
        _ => Err(err(StatusCode::BAD_REQUEST, "the config was refused")),
    }
}

#[utoipa::path(
    delete, path = "/plugins/{id}", tag = "Plugins",
    summary = "Remove an install",
    description = "Removes the install with its stored state, its secrets and its port assignments. The module's bytes go too when no other install uses them. An install managed by the plugins file is removed from the file instead.",
    params(("id" = String, Path, description = "The install id.", example = "3f9c1d0a7b2e4c58")),
    responses(
        (status = 204, description = "Removed."),
        (status = 404, description = "No such install.", body = crate::openapi::ErrorBody),
        (status = 409, description = "The install is managed by the plugins file.", body = ManagedError),
    )
)]
pub(super) async fn remove(
    State(st): State<PluginsState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !valid_id(&id) {
        return err(StatusCode::NOT_FOUND, "no such install");
    }
    if let Some(refused) = managed_refusal(&st, &headers, &id).await {
        return refused;
    }
    if let Some(ha) = &st.ha {
        let path = format!("/plugins/{id}");
        return propose_write_as(
            ha,
            WriteRequest::PluginDelete { id, now: now() },
            Method::DELETE,
            &path,
            String::new(),
            &ForwardHeaders::from_headers(&headers),
            |resp| match resp {
                WriteResponse::PluginApplied(_) => StatusCode::NO_CONTENT.into_response(),
                other => unexpected(&other),
            },
        )
        .await;
    }
    match blocking(&st, {
        let id = id.clone();
        move |s| s.delete(&id)
    })
    .await
    {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => err(StatusCode::NOT_FOUND, "no such install"),
        Err(e) => internal(e),
    }
}

// ---- webhooks ----

/// Turns the install's webhook on with a fresh token (enable and rotate are the same call).
/// The token is in this answer only; the store keeps its hash.
#[utoipa::path(
    post, path = "/plugins/{id}/webhook", tag = "Plugins",
    summary = "Enable an install's webhook (or rotate its token)",
    description = "Turns the install's inbound webhook on with a fresh bearer token; calling it again rotates the token and the old one stops \
working at once. The token is in this answer only: the store keeps its hash. The webhook is served on the separate \
`--plugin-webhook-listen` address at `path`, not on this API's port.",
    params(("id" = String, Path, description = "The install id.", example = "3f9c1d0a7b2e4c58")),
    responses(
        (status = 200, description = "The token and the path it is valid on.", body = WebhookAnswer),
        (status = 400, description = "The install did not approve the `on_webhook` trigger.", body = crate::openapi::ErrorBody),
        (status = 404, description = "No such install.", body = crate::openapi::ErrorBody),
        (status = 409, description = "A cluster member runs a build that cannot apply it yet.", body = crate::openapi::ErrorBody),
    )
)]
async fn enable_webhook(
    State(st): State<PluginsState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let record = match blocking(&st, {
        let id = id.clone();
        move |s| s.get(&id)
    })
    .await
    {
        Ok(Some(r)) if valid_id(&id) => r,
        Ok(_) => return err(StatusCode::NOT_FOUND, "no such install"),
        Err(e) => return internal(e),
    };
    if !record.approved.triggers.on_webhook {
        return err(
            StatusCode::BAD_REQUEST,
            "the install did not approve the on_webhook trigger",
        );
    }
    let token = super::hooks::new_token();
    let hash = Some(super::hooks::hash_token(&token));
    let rejected = match &st.ha {
        Some(ha) => {
            if let Err(why) = super::peer::check_support(ha).await {
                return err(StatusCode::CONFLICT, why);
            }
            let path = format!("/plugins/{id}/webhook");
            let (shown, hook_path) = (token.clone(), format!("/plugins/{id}/hook"));
            // A follower's proposal is forwarded and the leader mints its own token, so only
            // the node that appends the entry ever shows a token that matches it.
            return propose_write_as(
                ha,
                WriteRequest::PluginSetWebhook {
                    id,
                    token_hash: hash,
                },
                Method::POST,
                &path,
                String::new(),
                &ForwardHeaders::from_headers(&headers),
                move |resp| match resp {
                    WriteResponse::PluginApplied(_) => {
                        Json(serde_json::json!({ "token": shown, "path": hook_path }))
                            .into_response()
                    }
                    WriteResponse::PluginRejected(PluginReject::NoSuchInstall) => {
                        err(StatusCode::NOT_FOUND, "no such install")
                    }
                    WriteResponse::PluginRejected(PluginReject::Invalid) => err(
                        StatusCode::BAD_REQUEST,
                        "the install did not approve the on_webhook trigger",
                    ),
                    other => unexpected(&other),
                },
            )
            .await;
        }
        None => {
            let (id, hash) = (id.clone(), hash.clone());
            blocking(&st, move |s| s.set_webhook(&id, hash.as_deref())).await
        }
    };
    match rejected {
        Ok(Applied::Done(_)) => {
            tracing::info!(
                target: "wayhouse_controller::plugins::audit",
                what = "webhook enabled", install = %id, actor = ?actor(&headers).as_deref().unwrap_or("-"),
                "plugin webhook changed"
            );
            Json(serde_json::json!({ "token": token, "path": format!("/plugins/{id}/hook") }))
                .into_response()
        }
        Ok(Applied::NoSuchInstall) => err(StatusCode::NOT_FOUND, "no such install"),
        Ok(_) => err(StatusCode::BAD_REQUEST, "the webhook was refused"),
        Err(e) => internal(e),
    }
}

/// Turns the install's webhook off; the old token stops working at once.
#[utoipa::path(
    delete, path = "/plugins/{id}/webhook", tag = "Plugins",
    summary = "Turn an install's webhook off",
    description = "The old token stops working at once.",
    params(("id" = String, Path, description = "The install id.", example = "3f9c1d0a7b2e4c58")),
    responses(
        (status = 204, description = "Turned off."),
        (status = 400, description = "The change was refused: the install's record no longer validates (`the webhook was refused`).", body = crate::openapi::ErrorBody),
        (status = 404, description = "No such install.", body = crate::openapi::ErrorBody),
    )
)]
async fn revoke_webhook(
    State(st): State<PluginsState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !valid_id(&id) {
        return err(StatusCode::NOT_FOUND, "no such install");
    }
    if let Some(ha) = &st.ha {
        let path = format!("/plugins/{id}/webhook");
        return propose_write_as(
            ha,
            WriteRequest::PluginSetWebhook {
                id,
                token_hash: None,
            },
            Method::DELETE,
            &path,
            String::new(),
            &ForwardHeaders::from_headers(&headers),
            |resp| match resp {
                WriteResponse::PluginApplied(_) => StatusCode::NO_CONTENT.into_response(),
                WriteResponse::PluginRejected(PluginReject::NoSuchInstall) => {
                    err(StatusCode::NOT_FOUND, "no such install")
                }
                other => unexpected(&other),
            },
        )
        .await;
    }
    match blocking(&st, {
        let id = id.clone();
        move |s| s.set_webhook(&id, None)
    })
    .await
    {
        Ok(Applied::Done(_)) => {
            tracing::info!(
                target: "wayhouse_controller::plugins::audit",
                what = "webhook revoked", install = %id, actor = ?actor(&headers).as_deref().unwrap_or("-"),
                "plugin webhook changed"
            );
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(Applied::NoSuchInstall) => err(StatusCode::NOT_FOUND, "no such install"),
        Ok(_) => err(StatusCode::BAD_REQUEST, "the webhook was refused"),
        Err(e) => internal(e),
    }
}

// ---- secrets ----

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The install and its approved slot, or the `404` that says which is missing.
async fn approved_slot(st: &PluginsState, id: &str, slot: &str) -> Result<InstallRecord, ApiError> {
    if !valid_id(id) || !wayhouse_plugin_host::caps::valid_slot_name(slot) {
        return Err(err(StatusCode::NOT_FOUND, "no such install or secret slot"));
    }
    let record = blocking(st, {
        let id = id.to_string();
        move |s| s.get(&id)
    })
    .await
    .map_err(internal)?
    .ok_or_else(|| err(StatusCode::NOT_FOUND, "no such install"))?;
    if !record.approved.secrets.iter().any(|s| s.name == slot) {
        return Err(err(
            StatusCode::NOT_FOUND,
            "the install did not approve that secret slot",
        ));
    }
    Ok(record)
}

/// `{"value": "..."}`. Deliberately no `Debug`, and a parse failure never echoes the body.
/// The body of `PUT /plugins/{id}/secrets/{slot}`.
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct SecretBody {
    /// The secret's value.
    value: String,
}
type SecretValue = SecretBody;

/// Maps a secret write's Raft answer to a response.
fn secret_answer(resp: &WriteResponse) -> Result<(), ApiError> {
    match resp {
        WriteResponse::PluginApplied(_) => Ok(()),
        WriteResponse::PluginRejected(PluginReject::NoSuchInstall) => {
            Err(err(StatusCode::NOT_FOUND, "no such install"))
        }
        WriteResponse::PluginRejected(PluginReject::Invalid) => Err(err(
            StatusCode::BAD_REQUEST,
            "the secret was refused (slot not approved or malformed)",
        )),
        other => Err(unexpected(other)),
    }
}

#[utoipa::path(
    put, path = "/plugins/{id}/secrets/{slot}", tag = "Plugins",
    summary = "Set a secret slot",
    description = "Seals a value (at most 16 KiB body) under the controller's active secret key for a slot the install's approval declares. The \
plugin reads it only as `${secret:NAME}` in request headers to the hosts the slot is bound to. Needs `--plugin-secret-key-file` on \
the controller. The value is never logged or returned.",
    params(("id" = String, Path, description = "The install id.", example = "3f9c1d0a7b2e4c58"), ("slot" = String, Path, description = "The slot's name.", example = "API_KEY")),
    request_body = SecretValue,
    responses(
        (status = 200, description = "Stored.", body = SecretSet),
        (status = 400, description = "The body is not `{\"value\": \"...\"}`, the value's size is out of range, or the slot name is not valid.", body = crate::openapi::ErrorBody),
        (status = 404, description = "No such install, or the approval declares no such slot.", body = crate::openapi::ErrorBody),
        (status = 409, description = "The controller has no secret key, or an HA member lacks the active key or runs an older build.", body = crate::openapi::ErrorBody),
        (status = 503, description = "The cluster could not take the write.", body = crate::openapi::ErrorBody),
    )
)]
async fn put_secret(
    State(st): State<PluginsState>,
    headers: HeaderMap,
    Path((id, slot)): Path<(String, String)>,
    body: Bytes,
) -> Response {
    if let Err(r) = approved_slot(&st, &id, &slot).await {
        return r;
    }
    let Ok(parsed) = wayhouse_http::json::from_body::<SecretBody>(&body) else {
        // Never the parser's message: it can quote the submitted text.
        return err(
            StatusCode::BAD_REQUEST,
            "the body must be {\"value\": \"...\"}",
        );
    };
    let value = zeroize::Zeroizing::new(parsed.value.into_bytes());
    let sealed = match st.keyring.current().seal(&id, &slot, &value) {
        Ok(s) => s,
        Err(SealError::NoKey) => {
            return err(
                StatusCode::CONFLICT,
                "no secret key configured on this controller (--plugin-secret-key-file)",
            )
        }
        Err(SealError::Size) => {
            return err(
                StatusCode::BAD_REQUEST,
                format!(
                    "a secret must be {} to {} bytes",
                    wayhouse_plugin_host::secret::MIN_SECRET_BYTES,
                    super::secrets::MAX_SECRET_BYTES
                ),
            )
        }
        // Only `seal_cluster` checks a name; a slot was validated before it got here.
        Err(e @ SealError::Name) => return err(StatusCode::BAD_REQUEST, e.to_string()),
    };
    drop(value);
    if let Some(ha) = &st.ha {
        if let Err(why) = super::peer::check_support(ha).await {
            return err(StatusCode::CONFLICT, why);
        }
        // Mid-rotation, this node may hold a newer key than its peers: a secret sealed under it
        // would be unreadable on nodes and proxies that only have the old one.
        if let Err(why) = super::peer::check_active_key(ha, &sealed.key_id).await {
            return err(
                StatusCode::CONFLICT,
                format!(
                    "every node needs the active key {} first: {why}",
                    sealed.key_id
                ),
            );
        }
    }
    let (updated_at, actor) = (now(), actor(&headers));
    let result = match &st.ha {
        Some(ha) => {
            let entry = WriteRequest::PluginSecretSet {
                id: id.clone(),
                slot: slot.clone(),
                sealed: sealed.clone(),
                updated_at,
                actor,
            };
            match super::peer::propose_ciphertext(ha, entry).await {
                Ok(resp) => secret_answer(&resp),
                Err(why) => Err(err(StatusCode::SERVICE_UNAVAILABLE, why)),
            }
        }
        None => match blocking(&st, {
            let (id, slot, sealed) = (id.clone(), slot.clone(), sealed.clone());
            move |s| s.put_secret(&id, &slot, &sealed, updated_at)
        })
        .await
        {
            Ok(Applied::Done(_)) => {
                tracing::info!(
                    target: "wayhouse_controller::plugins::audit",
                    what = "set", install = %id, slot = %slot, key_id = %sealed.key_id,
                    actor = ?actor.as_deref().unwrap_or("-"), "plugin secret changed"
                );
                Ok(())
            }
            Ok(Applied::NoSuchInstall) => Err(err(StatusCode::NOT_FOUND, "no such install")),
            Ok(_) => Err(err(StatusCode::BAD_REQUEST, "the secret was refused")),
            Err(e) => Err(internal(e)),
        },
    };
    match result {
        Ok(()) => Json(serde_json::json!({
            "slot": slot, "set": true, "key_id": sealed.key_id, "updated_at": updated_at
        }))
        .into_response(),
        Err(r) => r,
    }
}

#[utoipa::path(
    delete, path = "/plugins/{id}/secrets/{slot}", tag = "Plugins",
    summary = "Clear a secret slot",
    description = "Removes the stored value.",
    params(("id" = String, Path, description = "The install id.", example = "3f9c1d0a7b2e4c58"), ("slot" = String, Path, description = "The slot's name.", example = "API_KEY")),
    responses(
        (status = 204, description = "Cleared."),
        (status = 404, description = "No such install or slot.", body = crate::openapi::ErrorBody),
        (status = 409, description = "An HA member runs an older build.", body = crate::openapi::ErrorBody),
    )
)]
async fn delete_secret(
    State(st): State<PluginsState>,
    headers: HeaderMap,
    Path((id, slot)): Path<(String, String)>,
) -> Response {
    if let Err(r) = approved_slot(&st, &id, &slot).await {
        return r;
    }
    if let Some(ha) = &st.ha {
        if let Err(why) = super::peer::check_revocation_support(ha).await {
            return err(StatusCode::CONFLICT, why);
        }
        let path = format!("/plugins/{id}/secrets/{slot}");
        let ha_for_purge = ha.clone();
        return propose_write_as(
            ha,
            WriteRequest::PluginSecretDelete {
                id,
                slot,
                actor: actor(&headers),
            },
            Method::DELETE,
            &path,
            String::new(),
            &ForwardHeaders::from_headers(&headers),
            move |resp| match secret_answer(&resp) {
                Ok(()) => {
                    // This runs where the entry was proposed: the leader.
                    super::peer::request_purge(&ha_for_purge);
                    StatusCode::NO_CONTENT.into_response()
                }
                Err(r) => r,
            },
        )
        .await;
    }
    match blocking(&st, {
        let (id, slot) = (id.clone(), slot.clone());
        move |s| s.delete_secret(&id, &slot)
    })
    .await
    {
        Ok(true) => {
            tracing::info!(
                target: "wayhouse_controller::plugins::audit",
                what = "delete", install = %id, slot = %slot, actor = ?actor(&headers).as_deref().unwrap_or("-"),
                "plugin secret changed"
            );
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => err(StatusCode::NOT_FOUND, "no such install"),
        Err(e) => internal(e),
    }
}

/// Why a secret that is set cannot be used on this node, or `None` when it can.
pub(crate) fn unreadable(
    keyring: &KeyringHandle,
    id: &str,
    slot: &str,
    sealed: &Sealed,
) -> Option<String> {
    let ring = keyring.current();
    if ring.is_empty() {
        return Some("held: no secret key".into());
    }
    match ring.open(id, slot, sealed) {
        Ok(_) => None,
        Err(OpenError::KeyMissing(k)) => Some(format!("held: key {k} missing")),
        Err(_) => Some("held: the stored secret does not authenticate".into()),
    }
}

/// Per approved slot: whether it is set, under which key, and whether this node can use it.
/// Never a value.
#[utoipa::path(
    get, path = "/plugins/{id}/secrets", tag = "Plugins",
    summary = "List an install's secret slots",
    description = "Per slot the install's approval declares: whether it is set, under which key and when, and whether this node can use it. Never a value.",
    params(("id" = String, Path, description = "The install id.", example = "3f9c1d0a7b2e4c58")),
    responses(
        (status = 200, description = "The slots.", body = SecretSlots),
        (status = 404, description = "No such install.", body = crate::openapi::ErrorBody),
    )
)]
async fn list_secrets(
    State(st): State<PluginsState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if !valid_id(&id) {
        return Err(err(StatusCode::NOT_FOUND, "no such install"));
    }
    let record = blocking(&st, {
        let id = id.clone();
        move |s| s.get(&id)
    })
    .await
    .map_err(internal)?
    .ok_or_else(|| err(StatusCode::NOT_FOUND, "no such install"))?;
    let mut slots = Vec::new();
    for slot in &record.approved.secrets {
        let stored = blocking(&st, {
            let (id, name) = (id.clone(), slot.name.clone());
            move |s| s.get_secret(&id, &name)
        })
        .await
        .map_err(internal)?;
        let status = match &stored {
            None => "unset".to_string(),
            Some(s) => {
                unreadable(&st.keyring, &id, &slot.name, &s.sealed).unwrap_or_else(|| "ok".into())
            }
        };
        slots.push(serde_json::json!({
            "slot": slot.name,
            "description": slot.description,
            "bound_hosts": slot.hosts,
            "set": stored.is_some(),
            "key_id": stored.as_ref().map(|s| s.sealed.key_id.clone()),
            "updated_at": stored.as_ref().map(|s| s.updated_at),
            "status": status,
        }));
    }
    Ok(Json(serde_json::json!({ "secrets": slots })))
}

/// Re-encrypts every secret under the active key (step 2 of a rotation). Runs on the
/// leader; refuses while a member lacks the active key.
#[utoipa::path(
    post, path = "/admin/plugins/secrets/rewrap", tag = "Plugins",
    summary = "Re-encrypt every plugin secret under the active key",
    description = "Step 2 of a key rotation: every secret that is sealed under an older key is opened and sealed again under the active one. \
It runs on the leader and is refused while a member lacks the active key.",
    responses(
        (status = 200, description = "What was done.", body = RewrapAnswer),
        (status = 409, description = "The controller has no secret key, or a member lacks the active key or runs an older build.", body = crate::openapi::ErrorBody),
        (status = 503, description = "The cluster could not take the write.", body = crate::openapi::ErrorBody),
    )
)]
async fn rewrap_secrets(State(st): State<PluginsState>, headers: HeaderMap) -> Response {
    if let Some(forwarded) = st
        .to_leader(
            Method::POST,
            "/admin/plugins/secrets/rewrap",
            &headers,
            Bytes::new(),
        )
        .await
    {
        return forwarded;
    }
    let ring = st.keyring.current();
    let Some(active) = ring.active_id().map(str::to_string) else {
        return err(
            StatusCode::CONFLICT,
            "no secret key configured on this controller",
        );
    };
    if let Some(ha) = &st.ha {
        if let Err(why) = super::peer::check_active_key(ha, &active).await {
            return err(
                StatusCode::CONFLICT,
                format!("every node needs the active key {active} first: {why}"),
            );
        }
        if let Err(why) = super::peer::check_revocation_support(ha).await {
            return err(StatusCode::CONFLICT, why);
        }
    }
    let stored = match blocking(&st, |s| s.all_secrets()).await {
        Ok(a) => a,
        Err(e) => return internal(e),
    };
    let (mut items, mut unreadable) = (Vec::new(), Vec::new());
    for s in stored
        .into_iter()
        .filter(|s| s.stored.sealed.key_id != active)
    {
        let label = format!("{}/{}", s.id, s.slot);
        match ring.open(&s.id, &s.slot, &s.stored.sealed) {
            Ok(value) => match ring.seal(&s.id, &s.slot, value.expose()) {
                Ok(sealed) => items.push(super::RewrapItem {
                    id: s.id,
                    slot: s.slot,
                    from_nonce: s.stored.sealed.nonce,
                    sealed,
                }),
                Err(_) => unreadable.push(label),
            },
            Err(_) => unreadable.push(label),
        }
    }
    let total = items.len();
    let skipped = if items.is_empty() {
        Vec::new()
    } else {
        let updated_at = now();
        match &st.ha {
            Some(ha) => {
                let entry = WriteRequest::PluginSecretRewrap { items, updated_at };
                match super::peer::propose_ciphertext(ha, entry).await {
                    Ok(WriteResponse::PluginRewrapped(skipped)) => {
                        super::peer::request_purge(ha);
                        skipped
                    }
                    Ok(other) => return unexpected(&other),
                    Err(why) => return err(StatusCode::SERVICE_UNAVAILABLE, why),
                }
            }
            None => match blocking(&st, move |s| s.rewrap(&items, updated_at)).await {
                Ok(skipped) => skipped,
                Err(e) => return internal(e),
            },
        }
    };
    tracing::warn!(
        actor = ?actor(&headers).as_deref().unwrap_or("-"),
        rewrapped = total - skipped.len(),
        skipped = skipped.len(),
        unreadable = unreadable.len(),
        key_id = %active,
        "plugin secrets rewrapped"
    );
    Json(serde_json::json!({
        "rewrapped": total - skipped.len(),
        "skipped": skipped,
        "unreadable": unreadable,
        "active_key_id": active,
    }))
    .into_response()
}

/// The key ids this node holds and, under HA, each member's (never key material).
#[utoipa::path(
    get, path = "/admin/plugins/secrets/keys", tag = "Plugins",
    summary = "The secret key ids each node holds",
    description = "Key ids only, never key material: this node's, and under HA each member's, so you can check that every node has the new key before a rotation.",
    responses((status = 200, description = "The key ids.", body = SecretKeys))
)]
async fn secret_keys(State(st): State<PluginsState>) -> Json<serde_json::Value> {
    let mut nodes = serde_json::Map::new();
    if let Some(ha) = &st.ha {
        nodes.insert(
            ha.node_id.to_string(),
            serde_json::json!(st.keyring.current().key_ids()),
        );
        for (id, who) in super::peer::whoami_all(ha).await {
            nodes.insert(
                id.to_string(),
                match who {
                    Ok(w) => serde_json::json!(w.secret_key_ids),
                    Err(why) => serde_json::json!({ "error": why.to_string() }),
                },
            );
        }
    }
    Json(serde_json::json!({
        "key_ids": st.keyring.current().key_ids(),
        "active": st.keyring.current().active_id(),
        "nodes": nodes,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;
    use wayhouse_plugin_host::{Limits, PluginHost};

    fn module(caps: &str) -> Vec<u8> {
        let caps = caps.replace('"', "\\\"");
        wat::parse_str(format!(
            r#"(module
  (@custom "wayhouse.plugin-abi" "\00\00\04\00")
  (@custom "wayhouse.plugin-caps" "{caps}")
  (import "wayhouse" "log" (func $log (param i32 i32 i32)))
  (memory (export "memory") 1)
  (func (export "alloc") (param i32) (result i32) (i32.const 0))
  (func (export "init") (param i32 i32))
  (func (export "on_timer")))"#
        ))
        .unwrap()
    }

    const CAPS: &str = r#"{"triggers":{"on_timer":true},"tick_interval_secs":30,"log":true}"#;

    fn state(token: Option<&str>) -> (PluginsState, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::kv::Db::open(dir.path()).unwrap();
        let host = Arc::new(PluginHost::new(Limits::default()).unwrap());
        let pool = Arc::new(CompilePool::new(host, 2, 4, Duration::from_secs(30)).unwrap());
        let store = PluginStore::open(&db).unwrap();
        (
            PluginsState {
                runner: Runner::new(store.clone(), pool.clone()),
                store,
                pool,
                auth_token: token.and_then(crate::fixed_token),
                ha: None,
                keyring: KeyringHandle::default(),
            },
            dir,
        )
    }

    /// The only test that opens `/plugin-routes/subscribe`, so holding every slot cannot disturb
    /// another.
    #[tokio::test]
    async fn route_subscribers_past_the_cap_are_refused_and_a_closed_stream_frees_its_slot() {
        use super::super::routes::{MAX_SUBSCRIBERS, SUBSCRIBERS};
        let (st, _d) = state(None);
        let app = router(st);
        let get = || {
            Request::get("/plugin-routes/subscribe")
                .header(wayhouse_http::protocol::HEADER, "1.0")
                .body(Body::empty())
                .unwrap()
        };
        let held = SUBSCRIBERS
            .try_acquire_many(MAX_SUBSCRIBERS as u32)
            .unwrap();
        let resp = app.clone().oneshot(get()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(resp.headers().contains_key("retry-after"));
        drop(held);
        let resp = app.clone().oneshot(get()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(SUBSCRIBERS.available_permits(), MAX_SUBSCRIBERS - 1);
        drop(resp);
        for _ in 0..100 {
            if SUBSCRIBERS.available_permits() == MAX_SUBSCRIBERS {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the slot of a closed stream was not given back");
    }

    async fn call(
        app: &Router,
        method: &str,
        uri: &str,
        body: Vec<u8>,
        token: Option<&str>,
    ) -> (StatusCode, serde_json::Value) {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json");
        if let Some(t) = token {
            req = req.header("authorization", format!("Bearer {t}"));
        }
        let resp = app
            .clone()
            .oneshot(req.body(Body::from(body)).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }

    async fn upload(app: &Router, m: &[u8]) -> String {
        let (status, v) = call(app, "POST", "/plugins/modules", m.to_vec(), None).await;
        assert_eq!(status, StatusCode::CREATED, "{v}");
        v["sha256"].as_str().unwrap().to_string()
    }

    fn install_body(sha: &str, approved: &str) -> Vec<u8> {
        format!(r#"{{"name":"demo","sha256":"{sha}","approved":{approved},"config":{{"a":1}}}}"#)
            .into_bytes()
    }

    #[tokio::test]
    async fn upload_reports_what_the_module_declares() {
        let (st, _d) = state(None);
        let app = router(st);
        let m = module(CAPS);
        let (status, v) = call(&app, "POST", "/plugins/modules", m.clone(), None).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(v["abi"], "0.4");
        assert_eq!(v["size"], m.len());
        assert_eq!(v["capabilities"]["log"], true);
        assert_eq!(v["capabilities"]["tick_interval_secs"], 30);
    }

    fn bound_module() -> Vec<u8> {
        let caps = r#"{"log":true,"http":{"hosts":[{"host":"${opt:panel}"}]}}"#;
        let manifest = r#"{"name":"bound","options":{"type":"object","required":["panel"],"properties":{"panel":{"type":"string"},"label":{"type":"string"}}},"bindings":[{"option":"panel","kind":"hostname"}]}"#;
        let esc = |s: &str| s.replace('"', "\\\"");
        wat::parse_str(format!(
            r#"(module
  (@custom "wayhouse.plugin-abi" "\00\00\04\00")
  (@custom "wayhouse.plugin-caps" "{}")
  (@custom "wayhouse.plugin-manifest" "{}")
  (import "wayhouse" "log" (func $log (param i32 i32 i32)))
  (memory (export "memory") 1)
  (func (export "alloc") (param i32) (result i32) (i32.const 0))
  (func (export "init") (param i32 i32)))"#,
            esc(caps),
            esc(manifest)
        ))
        .unwrap()
    }

    fn bound_install(sha: &str, approved: &str, config: &str) -> Vec<u8> {
        format!(r#"{{"name":"demo","sha256":"{sha}","approved":{approved},"config":{config}}}"#)
            .into_bytes()
    }

    const PANEL_CAPS: &str = r#"{"log":true,"http":{"hosts":[{"host":"p.example"}]}}"#;

    async fn install_bound(app: &Router, config: &str) -> String {
        let sha = upload(app, &bound_module()).await;
        let (status, rec) = call(
            app,
            "POST",
            "/plugins",
            bound_install(&sha, PANEL_CAPS, config),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{rec}");
        rec["id"].as_str().unwrap().to_string()
    }

    async fn put_config(app: &Router, id: &str, body: &str) -> (StatusCode, serde_json::Value) {
        let uri = format!("/plugins/{id}/config");
        call(app, "PUT", &uri, body.as_bytes().to_vec(), None).await
    }

    #[tokio::test]
    async fn a_config_edit_that_leaves_the_caps_alone_applies_without_approval() {
        let (st, _d) = state(None);
        let app = router(st.clone());
        let id = install_bound(&app, r#"{"panel":"p.example"}"#).await;
        let (status, rec) =
            put_config(&app, &id, r#"{"config":{"panel":"p.example","label":"x"}}"#).await;
        assert_eq!(status, StatusCode::OK, "{rec}");
        assert_eq!(rec["config"]["label"], "x");
        let stored = st.store.get(&id).unwrap().unwrap();
        assert_eq!(stored.config["label"], "x");
        assert_eq!(
            stored.approved.http.as_ref().unwrap().hosts[0].host,
            "p.example"
        );
    }

    #[tokio::test]
    async fn a_bound_edit_needs_the_new_approval_and_shows_both_sets() {
        let (st, _d) = state(None);
        let app = router(st.clone());
        let id = install_bound(&app, r#"{"panel":"p.example"}"#).await;
        let (status, needs) = put_config(&app, &id, r#"{"config":{"panel":"q.example"}}"#).await;
        assert_eq!(status, StatusCode::CONFLICT, "{needs}");
        assert_eq!(needs["reason"], "needs_approval");
        assert_eq!(needs["approved"]["http"]["hosts"][0]["host"], "p.example");
        assert_eq!(needs["effective"]["http"]["hosts"][0]["host"], "q.example");
        assert_eq!(
            st.store.get(&id).unwrap().unwrap().config["panel"],
            "p.example",
            "nothing changed"
        );
        // An approval that is not exactly the resolved set is refused.
        let wrong = r#"{"config":{"panel":"q.example"},"approved":{"log":true}}"#;
        let (status, v) = put_config(&app, &id, wrong).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
        assert_eq!(
            v["effective"]["http"]["hosts"][0]["host"], "q.example",
            "{v}"
        );
        let ok = format!(
            r#"{{"config":{{"panel":"q.example"}},"approved":{}}}"#,
            needs["effective"]
        );
        let (status, rec) = put_config(&app, &id, &ok).await;
        assert_eq!(status, StatusCode::OK, "{rec}");
        let stored = st.store.get(&id).unwrap().unwrap();
        assert_eq!(stored.config["panel"], "q.example");
        assert_eq!(
            stored.approved.http.as_ref().unwrap().hosts[0].host,
            "q.example"
        );
    }

    #[tokio::test]
    async fn a_config_edit_is_checked_against_the_options_and_the_install() {
        let (st, _d) = state(None);
        let app = router(st);
        let id = install_bound(&app, r#"{"panel":"p.example"}"#).await;
        let (status, _) = put_config(&app, &id, r#"{"config":{}}"#).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "missing option");
        let (status, _) = put_config(&app, &id, r#"{"config":{"panel":"p.example"},"x":1}"#).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "unknown field");
        let (status, _) = put_config(&app, &id, "not json").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = put_config(&app, "0000000000000000", r#"{"config":{}}"#).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = put_config(&app, "zz", r#"{"config":{}}"#).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_lost_race_answers_409_with_the_stale_reason() {
        let resp = stale_conflict();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 16)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["reason"], "stale");
    }

    #[tokio::test]
    async fn a_record_that_would_be_invalid_is_refused_with_its_reason() {
        let (st, _d) = state(None);
        let app = router(st.clone());
        let sha = upload(&app, &module(CAPS)).await;
        let (_, rec) = call(&app, "POST", "/plugins", install_body(&sha, CAPS), None).await;
        let id = rec["id"].as_str().unwrap();
        let mut record = st.store.get(id).unwrap().unwrap();
        record.webhook = Some(super::super::WebhookAuth {
            token_hash: "nope".into(),
        });
        st.store.write_record(&record).unwrap();
        let (status, v) = put_config(&app, id, r#"{"config":{}}"#).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
        assert!(
            v["error"].as_str().unwrap().contains("webhook token hash"),
            "{v}"
        );
    }

    #[tokio::test]
    async fn a_plain_module_takes_any_config_but_cannot_change_its_approval() {
        let (st, _d) = state(None);
        let app = router(st);
        let sha = upload(&app, &module(CAPS)).await;
        let (_, rec) = call(&app, "POST", "/plugins", install_body(&sha, CAPS), None).await;
        let id = rec["id"].as_str().unwrap();
        let (status, rec) = put_config(&app, id, r#"{"config":{"anything":[1,2]}}"#).await;
        assert_eq!(status, StatusCode::OK, "{rec}");
        let widened = r#"{"config":{},"approved":{"log":true,"state":{"max_bytes":8}}}"#;
        let (status, v) = put_config(&app, id, widened).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
    }

    #[tokio::test]
    async fn upload_shows_the_manifest_and_only_the_option_independent_caps() {
        let (st, _d) = state(None);
        let app = router(st);
        let (status, v) = call(&app, "POST", "/plugins/modules", bound_module(), None).await;
        assert_eq!(status, StatusCode::CREATED, "{v}");
        assert_eq!(v["manifest"]["name"], "bound");
        assert_eq!(v["manifest"]["bindings"][0]["option"], "panel");
        assert_eq!(v["capabilities"]["log"], true);
        assert!(
            v["capabilities"]["http"].is_null(),
            "bound sections are not shown as caps"
        );
    }

    #[tokio::test]
    async fn a_dry_run_resolves_the_set_and_installs_nothing() {
        let (st, _d) = state(None);
        let app = router(st.clone());
        let sha = upload(&app, &bound_module()).await;
        let body = format!(
            r#"{{"name":"demo","sha256":"{sha}","approved":{{"log":true}},"config":{{"panel":"p.example"}},"dry_run":true}}"#
        );
        let (status, v) = call(&app, "POST", "/plugins", body.into_bytes(), None).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!(v["effective"]["http"]["hosts"][0]["host"], "p.example");
        assert!(st.store.list().unwrap().is_empty());
    }

    #[tokio::test]
    async fn get_one_carries_the_manifest_of_its_module() {
        let (st, _d) = state(None);
        let app = router(st);
        let id = install_bound(&app, r#"{"panel":"p.example"}"#).await;
        let (status, v) = call(&app, "GET", &format!("/plugins/{id}"), Vec::new(), None).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!(v["config"]["panel"], "p.example");
        assert_eq!(v["manifest"]["bindings"][0]["option"], "panel");
    }

    #[tokio::test]
    async fn install_approves_the_resolved_set_only() {
        let (st, _d) = state(None);
        let app = router(st.clone());
        let sha = upload(&app, &bound_module()).await;
        let config = r#"{"panel":"p.example"}"#;
        // The approved set must be exactly what the options resolve to.
        for approved in [
            r#"{"log":true,"http":{"hosts":[{"host":"p.example"},{"host":"other.example"}]}}"#,
            r#"{"log":true,"http":{"hosts":[{"host":"p.example","allow_private":true}]}}"#,
            r#"{"log":true,"http":{"hosts":[{"host":"p.example"}]},"state":{"max_bytes":10}}"#,
            r#"{"log":true}"#,
            r#"{"log":true,"http":{"hosts":[{"host":"other.example"}]}}"#,
        ] {
            let (status, v) = call(
                &app,
                "POST",
                "/plugins",
                bound_install(&sha, approved, config),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{approved}: {v}");
            assert!(v["error"].as_str().unwrap().contains("p.example"), "{v}");
            assert_eq!(
                v["effective"]["http"]["hosts"][0]["host"], "p.example",
                "{v}"
            );
        }
        assert!(st.store.list().unwrap().is_empty());
        let (status, v) = call(
            &app,
            "POST",
            "/plugins",
            bound_install(&sha, PANEL_CAPS, config),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{v}");
    }

    #[tokio::test]
    async fn install_refuses_options_that_do_not_fit_or_resolve_badly() {
        let (st, _d) = state(None);
        let app = router(st.clone());
        let sha = upload(&app, &bound_module()).await;
        for config in [
            r#"{}"#,
            r#"{"panel":1}"#,
            r#"{"panel":"*.example.com"}"#,
            r#"{"panel":"https://p.example"}"#,
            r#"[]"#,
        ] {
            let (status, v) = call(
                &app,
                "POST",
                "/plugins",
                bound_install(&sha, PANEL_CAPS, config),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{config}: {v}");
        }
        assert!(st.store.list().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_non_bound_option_is_free_to_differ_between_installs() {
        let (st, _d) = state(None);
        let app = router(st.clone());
        let sha = upload(&app, &bound_module()).await;
        for label in ["one", "two"] {
            let config = format!(r#"{{"panel":"p.example","label":"{label}"}}"#);
            let (status, v) = call(
                &app,
                "POST",
                "/plugins",
                bound_install(&sha, PANEL_CAPS, &config),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "{v}");
        }
    }

    #[tokio::test]
    async fn status_is_404_for_an_unknown_install_and_empty_before_the_first_tick() {
        let (st, _d) = state(None);
        let app = router(st);
        let (status, _) = call(&app, "GET", "/plugins/nope/status", Vec::new(), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let sha = upload(&app, &module(CAPS)).await;
        let (_, rec) = call(&app, "POST", "/plugins", install_body(&sha, CAPS), None).await;
        let uri = format!("/plugins/{}/status", rec["id"].as_str().unwrap());
        let (status, v) = call(&app, "GET", &uri, Vec::new(), None).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!(v["ticks"], 0);
        assert!(v["last_ok"].is_null());
        assert_eq!(v["logs"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn a_bad_module_is_a_400_and_stores_nothing() {
        let (st, _d) = state(None);
        let app = router(st.clone());
        let (status, _) = call(&app, "POST", "/plugins/modules", b"junk".to_vec(), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(st.store.list().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_oversize_body_is_refused() {
        let (st, _d) = state(None);
        let app = router(st);
        let big = vec![0u8; MAX_MODULE_BYTES + 1];
        let (status, _) = call(&app, "POST", "/plugins/modules", big, None).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn install_records_the_approval_and_lists_it() {
        let (st, _d) = state(None);
        let app = router(st);
        let sha = upload(&app, &module(CAPS)).await;
        let (status, rec) = call(&app, "POST", "/plugins", install_body(&sha, CAPS), None).await;
        assert_eq!(status, StatusCode::CREATED, "{rec}");
        assert_eq!(rec["sha256"], sha);
        assert_eq!(rec["enabled"], true);
        assert_eq!(rec["approved"]["log"], true);
        let id = rec["id"].as_str().unwrap();
        assert_eq!(id.len(), 16);
        let (_, listed) = call(&app, "GET", "/plugins", vec![], None).await;
        assert_eq!(listed.as_array().unwrap().len(), 1);
        let (status, one) = call(&app, "GET", &format!("/plugins/{id}"), vec![], None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(one["name"], "demo");
    }

    #[tokio::test]
    async fn approving_less_than_declared_is_refused_and_stores_nothing() {
        let (st, _d) = state(None);
        let app = router(st.clone());
        let sha = upload(&app, &module(CAPS)).await;
        let narrower = r#"{"triggers":{"on_timer":true},"tick_interval_secs":30}"#;
        let (status, v) = call(&app, "POST", "/plugins", install_body(&sha, narrower), None).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
        assert!(v["error"].as_str().unwrap().contains("log"));
        assert!(st.store.list().unwrap().is_empty());
    }

    #[tokio::test]
    async fn install_needs_an_uploaded_module_and_a_valid_name() {
        let (st, _d) = state(None);
        let app = router(st);
        let (status, _) = call(&app, "POST", "/plugins", install_body("nope", CAPS), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let sha = upload(&app, &module(CAPS)).await;
        let body = format!(r#"{{"name":"Bad Name","sha256":"{sha}","approved":{CAPS}}}"#);
        let (status, _) = call(&app, "POST", "/plugins", body.into_bytes(), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    const HOOK_CAPS: &str =
        r#"{"triggers":{"on_timer":true,"on_webhook":true},"tick_interval_secs":30,"log":true}"#;

    /// `on_webhook` answers `202` with an `x-run` header and the body `ok`.
    fn hook_module() -> Vec<u8> {
        let caps = HOOK_CAPS.replace('"', "\\\"");
        let resp = r#"{"status":202,"headers":{"X-Run":"1"},"body":"b2s="}"#;
        let (len, resp) = (resp.len(), resp.replace('"', "\\\""));
        wat::parse_str(format!(
            r#"(module
  (@custom "wayhouse.plugin-abi" "\00\00\04\00")
  (@custom "wayhouse.plugin-caps" "{caps}")
  (import "wayhouse" "log" (func $log (param i32 i32 i32)))
  (import "wayhouse" "webhook_respond" (func $respond (param i32 i32) (result i32)))
  (memory (export "memory") 2)
  (data (i32.const 60000) "{resp}")
  (global $bump (mut i32) (i32.const 1024))
  (func (export "alloc") (param i32) (result i32) (local $p i32)
    (local.set $p (global.get $bump))
    (global.set $bump (i32.add (global.get $bump) (local.get 0)))
    (local.get $p))
  (func (export "init") (param i32 i32))
  (func (export "on_timer"))
  (func (export "on_webhook") (param i32 i32)
    (drop (call $respond (i32.const 60000) (i32.const {len})))))"#
        ))
        .unwrap()
    }

    async fn hit(
        app: &Router,
        uri: &str,
        token: Option<&str>,
        body: Vec<u8>,
    ) -> (StatusCode, axum::http::HeaderMap) {
        let mut req = Request::builder().method("POST").uri(uri);
        if let Some(t) = token {
            req = req.header("authorization", format!("Bearer {t}"));
        }
        let mut req = req.body(Body::from(body)).unwrap();
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(wayhouse_http::tls::PeerAddr(
                "203.0.113.9:4000".parse().unwrap(),
            )));
        let resp = app.clone().oneshot(req).await.unwrap();
        (resp.status(), resp.headers().clone())
    }

    #[tokio::test]
    async fn a_backend_health_report_is_taken_and_a_bad_one_refused() {
        let (st, _d) = state(None);
        let app = router(st);
        let post = |body: &'static [u8]| {
            let mut req = Request::builder()
                .method("POST")
                .uri("/backend-health")
                .header(
                    wayhouse_http::protocol::HEADER,
                    wayhouse_http::protocol::ProtocolVersion::current().to_string(),
                )
                .body(Body::from(body))
                .unwrap();
            req.extensions_mut()
                .insert(axum::extract::ConnectInfo(wayhouse_http::tls::PeerAddr(
                    "203.0.113.9:4000".parse().unwrap(),
                )));
            let app = app.clone();
            async move { app.oneshot(req).await.unwrap().status() }
        };
        let ok = br#"{"proxy":"p1","full":true,"backends":[{"addr":"10.0.0.5:25565","up":false}]}"#;
        assert_eq!(post(ok).await, StatusCode::NO_CONTENT);
        assert_eq!(post(b"nope").await, StatusCode::BAD_REQUEST);
        // With a node, and with a bad one.
        let with_node = br#"{"proxy":"p1","full":true,"backends":[],"node":{"instance":"fra-1","region":"eu","tags":{"tier":"edge"},"public_addrs":["203.0.113.10","2001:db8::10"],"ready":true,"draining":false}}"#;
        assert_eq!(post(with_node).await, StatusCode::NO_CONTENT);
        let bad_addr = br#"{"proxy":"p1","backends":[],"node":{"instance":"x","public_addrs":["nope"],"ready":true,"draining":false}}"#;
        assert_eq!(post(bad_addr).await, StatusCode::BAD_REQUEST);
        let bad_label = br#"{"proxy":"p1","backends":[],"node":{"instance":"x","region":"a b","ready":true,"draining":false}}"#;
        assert_eq!(post(bad_label).await, StatusCode::BAD_REQUEST);
        assert_eq!(
            post(br#"{"proxy":"","backends":[]}"#).await,
            StatusCode::BAD_REQUEST
        );
    }

    #[tokio::test]
    async fn a_webhook_is_enabled_with_a_token_shown_once_and_guarded_by_it() {
        let (st, _d) = state(None);
        let app = router(st.clone());
        // An install that never approved on_webhook cannot enable one.
        let sha = upload(&app, &module(CAPS)).await;
        let (_, plain) = call(&app, "POST", "/plugins", install_body(&sha, CAPS), None).await;
        let plain_id = plain["id"].as_str().unwrap();
        let (status, _) = call(
            &app,
            "POST",
            &format!("/plugins/{plain_id}/webhook"),
            vec![],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let sha = upload(&app, &hook_module()).await;
        let (_, rec) = call(
            &app,
            "POST",
            "/plugins",
            install_body(&sha, HOOK_CAPS),
            None,
        )
        .await;
        let id = rec["id"].as_str().unwrap().to_string();
        let (status, shown) = call(
            &app,
            "POST",
            &format!("/plugins/{id}/webhook"),
            vec![],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{shown}");
        let token = shown["token"].as_str().unwrap().to_string();
        let path = shown["path"].as_str().unwrap().to_string();
        assert_eq!(path, format!("/plugins/{id}/hook"));
        // The record keeps the hash, never the token; the listing does not show it either.
        let stored = serde_json::to_string(&st.store.get(&id).unwrap().unwrap()).unwrap();
        assert!(!stored.contains(&token));
        let (_, listed) = call(&app, "GET", "/plugins", vec![], None).await;
        assert!(!listed.to_string().contains(&token));

        let hooks = super::super::hooks::router(super::super::hooks::HookState::new(
            st.store.clone(),
            st.runner.clone(),
            None,
        ));
        let (ok, headers) = hit(&hooks, &path, Some(&token), b"{}".to_vec()).await;
        assert_eq!(ok, StatusCode::ACCEPTED);
        assert_eq!(headers["x-run"], "1");
        {
            // The `plugin_webhooks` kill switch answers 503 before the token is even looked at.
            let _off = wayhouse_config::features::off_here(&["plugin_webhooks"]);
            let (status, headers) = hit(&hooks, &path, Some(&token), b"{}".to_vec()).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            assert!(headers.contains_key("retry-after"));
            assert!(!headers.contains_key("x-run"));
        }
        // Missing, wrong and unknown-install tokens all look the same.
        for (uri, tok) in [
            (path.as_str(), None),
            (path.as_str(), Some("whk_wrong")),
            ("/plugins/p-unknown/hook", Some(token.as_str())),
        ] {
            assert_eq!(
                hit(&hooks, uri, tok, vec![]).await.0,
                StatusCode::UNAUTHORIZED
            );
        }
        // Over the body cap: 413, before the guest runs.
        let big = vec![0u8; wayhouse_plugin_host::webhook::MAX_WEBHOOK_BODY + 1];
        assert_eq!(
            hit(&hooks, &path, Some(&token), big).await.0,
            StatusCode::PAYLOAD_TOO_LARGE
        );

        // Rotating swaps the token; revoking turns the webhook off.
        let (_, again) = call(
            &app,
            "POST",
            &format!("/plugins/{id}/webhook"),
            vec![],
            None,
        )
        .await;
        let rotated = again["token"].as_str().unwrap().to_string();
        assert_ne!(rotated, token);
        assert_eq!(
            hit(&hooks, &path, Some(&token), vec![]).await.0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            hit(&hooks, &path, Some(&rotated), vec![]).await.0,
            StatusCode::ACCEPTED
        );
        let (status, _) = call(
            &app,
            "DELETE",
            &format!("/plugins/{id}/webhook"),
            vec![],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(
            hit(&hooks, &path, Some(&rotated), vec![]).await.0,
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn the_webhook_budgets_follow_the_flags() {
        let (st, _d) = state(None);
        let hooks = super::super::hooks::router(
            super::super::hooks::HookState::new(st.store.clone(), st.runner.clone(), None)
                .with_rates((1.0, 2.0), (10.0, 20.0)),
        );
        let mut seen = Vec::new();
        for _ in 0..4 {
            seen.push(
                hit(&hooks, "/plugins/p-x/hook", Some("whk_guess"), vec![])
                    .await
                    .0,
            );
        }
        // A burst of 2: two refused tokens, then the source budget answers.
        assert_eq!(
            seen,
            [
                StatusCode::UNAUTHORIZED,
                StatusCode::UNAUTHORIZED,
                StatusCode::TOO_MANY_REQUESTS,
                StatusCode::TOO_MANY_REQUESTS
            ]
        );
    }

    #[tokio::test]
    async fn one_source_is_rate_limited_before_any_token_is_compared() {
        let (st, _d) = state(None);
        let hooks = super::super::hooks::router(super::super::hooks::HookState::new(
            st.store.clone(),
            st.runner.clone(),
            None,
        ));
        let mut seen = Vec::new();
        for _ in 0..30 {
            seen.push(
                hit(&hooks, "/plugins/p-x/hook", Some("whk_guess"), vec![])
                    .await
                    .0,
            );
        }
        assert_eq!(seen[0], StatusCode::UNAUTHORIZED);
        assert!(seen.contains(&StatusCode::TOO_MANY_REQUESTS), "{seen:?}");
    }

    #[tokio::test]
    async fn enable_disable_and_delete_manage_the_install() {
        let (st, _d) = state(None);
        let app = router(st.clone());
        let sha = upload(&app, &module(CAPS)).await;
        let (_, rec) = call(&app, "POST", "/plugins", install_body(&sha, CAPS), None).await;
        let id = rec["id"].as_str().unwrap().to_string();
        let (_, v) = call(
            &app,
            "POST",
            &format!("/plugins/{id}/disable"),
            vec![],
            None,
        )
        .await;
        assert_eq!(v["enabled"], false);
        let (_, v) = call(&app, "POST", &format!("/plugins/{id}/enable"), vec![], None).await;
        assert_eq!(v["enabled"], true);
        let (status, _) = call(&app, "DELETE", &format!("/plugins/{id}"), vec![], None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(st.store.get_blob(&sha).unwrap().is_none());
        let (status, _) = call(&app, "GET", &format!("/plugins/{id}"), vec![], None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = call(&app, "DELETE", &format!("/plugins/{id}"), vec![], None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn suspending_a_capability_is_a_put_and_needs_no_new_approval() {
        let (st, _d) = state(None);
        let app = router(st.clone());
        let sha = upload(&app, &module(CAPS)).await;
        let (_, rec) = call(&app, "POST", "/plugins", install_body(&sha, CAPS), None).await;
        let id = rec["id"].as_str().unwrap().to_string();
        let path = format!("/plugins/{id}/suspended");
        let (status, v) = call(
            &app,
            "PUT",
            &path,
            br#"{"suspended":["log"]}"#.to_vec(),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!(v["suspended"], serde_json::json!(["log"]));
        assert_eq!(v["approved"], rec["approved"]);
        let (status, v) = call(
            &app,
            "PUT",
            &path,
            br#"{"suspended":["bogus"]}"#.to_vec(),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
        let (status, _) = call(&app, "PUT", &path, br#"{"suspended":[]}"#.to_vec(), None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(st.store.get(&id).unwrap().unwrap().suspended.is_empty());
        let (status, _) = call(
            &app,
            "PUT",
            "/plugins/0123456789abcdef/suspended",
            br#"{"suspended":[]}"#.to_vec(),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn two_installs_share_one_blob() {
        let (st, _d) = state(None);
        let app = router(st.clone());
        let sha = upload(&app, &module(CAPS)).await;
        let sha2 = upload(&app, &module(CAPS)).await;
        assert_eq!(sha, sha2);
        let (_, a) = call(&app, "POST", "/plugins", install_body(&sha, CAPS), None).await;
        let (_, b) = call(&app, "POST", "/plugins", install_body(&sha, CAPS), None).await;
        assert_ne!(a["id"], b["id"]);
        let id_a = a["id"].as_str().unwrap();
        call(&app, "DELETE", &format!("/plugins/{id_a}"), vec![], None).await;
        assert!(st.store.get_blob(&sha).unwrap().is_some());
    }

    #[tokio::test]
    async fn an_unused_upload_can_be_deleted_over_http() {
        let (st0, _d0) = state(None);
        let (status, _) = call(
            &router(st0),
            "DELETE",
            "/plugins/modules/..%2Fx",
            vec![],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (st, _d) = state(None);
        let app = router(st.clone());
        let sha = upload(&app, &module(CAPS)).await;
        let (status, _) = call(
            &app,
            "DELETE",
            &format!("/plugins/modules/{sha}"),
            vec![],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(st.store.get_blob(&sha).unwrap().is_none());
        let (status, _) = call(
            &app,
            "DELETE",
            &format!("/plugins/modules/{sha}"),
            vec![],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let sha = upload(&app, &module(CAPS)).await;
        call(&app, "POST", "/plugins", install_body(&sha, CAPS), None).await;
        let (status, _) = call(
            &app,
            "DELETE",
            &format!("/plugins/modules/{sha}"),
            vec![],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(st.store.get_blob(&sha).unwrap().is_some());
    }

    #[tokio::test]
    async fn a_recorded_install_with_a_problem_is_created_with_a_warning() {
        let (st, _d) = state(None);
        let app = router(st);
        let sha = upload(&app, &module(CAPS)).await;
        let (_, v) = call(&app, "POST", "/plugins", install_body(&sha, CAPS), None).await;
        let record: InstallRecord = serde_json::from_value(v).unwrap();
        let resp = created_with_warning(&record, Some("upload the module again"));
        assert_eq!(resp.status(), StatusCode::CREATED);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["id"], serde_json::json!(record.id));
        assert_eq!(body["warning"], "upload the module again");
        let plain = created_with_warning(&record, None);
        let bytes = axum::body::to_bytes(plain.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(body.get("warning").is_none());
    }

    #[tokio::test]
    async fn a_full_compile_queue_answers_503() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::kv::Db::open(dir.path()).unwrap();
        let host = Arc::new(PluginHost::new(Limits::default()).unwrap());
        // A zero timeout times every compile out.
        let pool = Arc::new(CompilePool::new(host, 1, 1, Duration::ZERO).unwrap());
        let store = PluginStore::open(&db).unwrap();
        let st = PluginsState {
            runner: Runner::new(store.clone(), pool.clone()),
            store,
            pool,
            auth_token: None,
            ha: None,
            keyring: KeyringHandle::default(),
        };
        let app = router(st);
        let sha = upload(&app, &module(CAPS)).await;
        let (status, _) = call(&app, "POST", "/plugins", install_body(&sha, CAPS), None).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn a_busy_compile_pool_answers_503_at_once_not_after_the_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::kv::Db::open(dir.path()).unwrap();
        let host = Arc::new(PluginHost::new(Limits::default()).unwrap());
        // One worker, one queue slot, and a timeout so long that only `Busy` can be quick.
        let pool = Arc::new(CompilePool::new(host, 1, 1, Duration::from_secs(60)).unwrap());
        let store = PluginStore::open(&db).unwrap();
        let st = PluginsState {
            runner: Runner::new(store.clone(), pool.clone()),
            store,
            pool: pool.clone(),
            auth_token: None,
            ha: None,
            keyring: KeyringHandle::default(),
        };
        let app = router(st);
        let sha = upload(&app, &module(CAPS)).await;
        // Hold the worker, then fill the queue slot behind it.
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
        let (p1, p2) = (pool.clone(), pool.clone());
        let holder = std::thread::spawn(move || {
            p1.call(move || {
                let _ = started_tx.send(());
                let _ = gate_rx.recv();
            })
        });
        started_rx.recv().unwrap();
        let queued = std::thread::spawn(move || p2.call(|| ()));
        tokio::time::sleep(Duration::from_millis(300)).await;
        let began = std::time::Instant::now();
        let (status, _) = call(&app, "POST", "/plugins", install_body(&sha, CAPS), None).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            began.elapsed() < Duration::from_secs(10),
            "a full queue must refuse at once, not wait for the compile timeout"
        );
        drop(gate_tx);
        holder.join().unwrap().unwrap();
        queued.join().unwrap().unwrap();
    }

    #[tokio::test]
    async fn the_bearer_token_is_required_when_one_is_set() {
        let (st, _d) = state(Some("sekrit-sekrit-sekrit"));
        let app = router(st);
        let (status, _) = call(&app, "GET", "/plugins", vec![], None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = call(
            &app,
            "GET",
            "/plugins",
            vec![],
            Some("sekrit-sekrit-sekrit"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn the_disabled_router_answers_501_with_the_reason() {
        let app = disabled_router("plugins are off");
        let (status, v) = call(&app, "GET", "/plugins", vec![], None).await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
        assert_eq!(v["error"], "plugins are off");
        let (status, _) = call(&app, "POST", "/plugins/x/enable", vec![], None).await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
    }

    // ---- under HA (a single-node Raft group that leads itself) ----

    async fn ha_state() -> (PluginsState, tempfile::TempDir) {
        let (handle, _cluster, store, dir) =
            crate::ha::test_support::single_node_with_plugins(1, "127.0.0.1:1").await;
        let host = Arc::new(PluginHost::new(Limits::default()).unwrap());
        let pool = Arc::new(CompilePool::new(host, 2, 4, Duration::from_secs(30)).unwrap());
        (
            PluginsState {
                runner: Runner::new_ha(store.clone(), pool.clone(), handle.clone()),
                store,
                pool,
                auth_token: None,
                ha: Some(handle),
                keyring: KeyringHandle::default(),
            },
            dir,
        )
    }

    #[tokio::test]
    async fn under_ha_install_toggle_and_delete_go_through_the_replicated_state() {
        let (st, _d) = ha_state().await;
        let app = router(st.clone());
        let sha = upload(&app, &module(CAPS)).await;
        let (status, rec) = call(&app, "POST", "/plugins", install_body(&sha, CAPS), None).await;
        assert_eq!(status, StatusCode::CREATED, "{rec}");
        let id = rec["id"].as_str().unwrap().to_string();
        // The record is in the state machine's store, put there by an applied entry.
        assert_eq!(st.store.get(&id).unwrap().unwrap().name, "demo");
        assert!(st.store.applied_index().unwrap().is_some());

        let (status, v) = call(
            &app,
            "POST",
            &format!("/plugins/{id}/disable"),
            vec![],
            None,
        )
        .await;
        assert_eq!(
            (status, &v["enabled"]),
            (StatusCode::OK, &serde_json::json!(false))
        );
        let (_, v) = call(&app, "POST", &format!("/plugins/{id}/enable"), vec![], None).await;
        assert_eq!(v["enabled"], true);

        let (status, _) = call(&app, "DELETE", &format!("/plugins/{id}"), vec![], None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(st.store.get(&id).unwrap().is_none());
        let (status, _) = call(&app, "DELETE", &format!("/plugins/{id}"), vec![], None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = call(
            &app,
            "POST",
            "/plugins/00000000000000ff/enable",
            vec![],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn under_ha_the_install_checks_still_run_on_the_leader() {
        let (st, _d) = ha_state().await;
        let app = router(st.clone());
        let sha = upload(&app, &module(CAPS)).await;
        let narrower = r#"{"triggers":{"on_timer":true},"tick_interval_secs":30}"#;
        let (status, _) = call(&app, "POST", "/plugins", install_body(&sha, narrower), None).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let missing = install_body(&"0".repeat(64), CAPS);
        let (status, _) = call(&app, "POST", "/plugins", missing, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = call(&app, "POST", "/plugins", b"{".to_vec(), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(st.store.list().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_malformed_body_is_422_when_the_json_is_fine_and_400_when_it_is_not() {
        let (st, _d) = state(None);
        let app = router(st);
        let (status, _) = call(&app, "POST", "/plugins", br#"{"nope":1}"#.to_vec(), None).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let (status, _) = call(&app, "POST", "/plugins", b"{".to_vec(), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn an_id_that_is_not_an_install_id_is_404_before_anything_is_forwarded() {
        let (st, _d) = ha_state().await;
        let app = router(st);
        for id in ["..%2Fconfig", "nope", "00000000000000FF"] {
            for (m, suffix) in [("GET", "/status"), ("POST", "/enable"), ("DELETE", "")] {
                let (status, _) =
                    call(&app, m, &format!("/plugins/{id}{suffix}"), vec![], None).await;
                assert_eq!(status, StatusCode::NOT_FOUND, "{m} {id}{suffix}");
            }
        }
    }
    const SECRET_CAPS: &str = r#"{"triggers":{"on_timer":true},"tick_interval_secs":30,"log":true,"http":{"hosts":[{"host":"panel.example","port":8443}]},"secrets":[{"name":"PANEL_TOKEN","hosts":["panel.example"]}]}"#;
    const KEY_A: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
    const SENTINEL: &str = "sentinel-secret-value-9f3a1c77";

    fn with_key(st: &mut PluginsState, text: &str) {
        st.keyring = KeyringHandle::new(super::super::secrets::Keyring::parse(text).unwrap());
    }

    async fn installed(app: &Router) -> String {
        let sha = upload(app, &module(SECRET_CAPS)).await;
        let (status, rec) = call(
            app,
            "POST",
            "/plugins",
            install_body(&sha, SECRET_CAPS),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{rec}");
        rec["id"].as_str().unwrap().to_string()
    }

    fn put(v: &str) -> Vec<u8> {
        serde_json::json!({ "value": v }).to_string().into_bytes()
    }

    #[tokio::test]
    async fn a_secret_needs_a_key_an_approved_slot_and_a_sane_size() {
        let (mut st, _d) = state(None);
        let store = st.store.clone();
        let app = router(st.clone());
        let id = installed(&app).await;
        let uri = format!("/plugins/{id}/secrets/PANEL_TOKEN");
        // No key on the node: 409.
        let (status, v) = call(&app, "PUT", &uri, put(SENTINEL), None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{v}");
        with_key(&mut st, KEY_A);
        let app = router(st);
        // Unapproved slot: 404.
        let (status, _) = call(
            &app,
            "PUT",
            &format!("/plugins/{id}/secrets/OTHER"),
            put(SENTINEL),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        // Too short: 400, and the answer never echoes the value.
        let (status, v) = call(&app, "PUT", &uri, put("short"), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(!v.to_string().contains("short\""), "{v}");
        // A body that is not the expected shape: 400 without quoting it.
        let (status, v) = call(
            &app,
            "PUT",
            &uri,
            format!(r#"{{"value":"{SENTINEL}","x":1}}"#).into_bytes(),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(!v.to_string().contains(SENTINEL), "{v}");
        assert!(store.get_secret(&id, "PANEL_TOKEN").unwrap().is_none());
        // Good write.
        let (status, v) = call(&app, "PUT", &uri, put(SENTINEL), None).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert!(!v.to_string().contains(SENTINEL));
        assert!(store.get_secret(&id, "PANEL_TOKEN").unwrap().is_some());
        // The listing carries state, never a value.
        let (status, v) = call(&app, "GET", &format!("/plugins/{id}/secrets"), vec![], None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(v["secrets"][0]["set"], true);
        assert_eq!(v["secrets"][0]["status"], "ok");
        assert!(!v.to_string().contains(SENTINEL));
        // Delete.
        let (status, _) = call(&app, "DELETE", &uri, vec![], None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(store.get_secret(&id, "PANEL_TOKEN").unwrap().is_none());
    }

    #[tokio::test]
    async fn deleting_an_install_removes_its_secrets() {
        let (mut st, _d) = state(None);
        with_key(&mut st, KEY_A);
        let store = st.store.clone();
        let app = router(st);
        let id = installed(&app).await;
        let uri = format!("/plugins/{id}/secrets/PANEL_TOKEN");
        let (status, _) = call(&app, "PUT", &uri, put(SENTINEL), None).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = call(&app, "DELETE", &format!("/plugins/{id}"), vec![], None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(store.get_secret(&id, "PANEL_TOKEN").unwrap().is_none());
        assert!(store.all_secrets().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_plaintext_never_reaches_the_database_files() {
        use base64::Engine;
        let (mut st, dir) = state(None);
        with_key(&mut st, KEY_A);
        let app = router(st);
        let id = installed(&app).await;
        let (status, _) = call(
            &app,
            "PUT",
            &format!("/plugins/{id}/secrets/PANEL_TOKEN"),
            put(SENTINEL),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let b64 = base64::engine::general_purpose::STANDARD.encode(SENTINEL);
        let mut files = 0;
        for entry in walk(dir.path()) {
            let bytes = std::fs::read(&entry).unwrap_or_default();
            files += 1;
            for needle in [SENTINEL.as_bytes(), b64.as_bytes()] {
                assert!(
                    !bytes.windows(needle.len()).any(|w| w == needle),
                    "plaintext found in {}",
                    entry.display()
                );
            }
        }
        assert!(files > 0);
    }

    fn walk(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut out = Vec::new();
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(walk(&p));
            } else {
                out.push(p);
            }
        }
        out
    }

    #[tokio::test]
    async fn a_key_missing_here_shows_as_held_in_the_listing() {
        let (mut st, _d) = state(None);
        with_key(&mut st, KEY_A);
        let keyring = st.keyring.clone();
        let app = router(st.clone());
        let id = installed(&app).await;
        let (status, _) = call(
            &app,
            "PUT",
            &format!("/plugins/{id}/secrets/PANEL_TOKEN"),
            put(SENTINEL),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        drop(keyring);
        // A node whose keyring lacks the key the secret was sealed under.
        let mut other = st.clone();
        with_key(&mut other, "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=");
        let app2 = router(other);
        let (_, v) = call(
            &app2,
            "GET",
            &format!("/plugins/{id}/secrets"),
            vec![],
            None,
        )
        .await;
        let status = v["secrets"][0]["status"].as_str().unwrap();
        assert!(status.starts_with("held: key "), "{status}");
        // And one with no key at all.
        let mut bare = st;
        bare.keyring = KeyringHandle::default();
        let (_, v) = call(
            &router(bare),
            "GET",
            &format!("/plugins/{id}/secrets"),
            vec![],
            None,
        )
        .await;
        assert_eq!(v["secrets"][0]["status"], "held: no secret key");
    }
    #[tokio::test]
    async fn rotation_rewraps_under_the_new_key_and_retiring_early_holds() {
        let (mut st, _d) = state(None);
        with_key(&mut st, KEY_A);
        let app = router(st.clone());
        let id = installed(&app).await;
        let uri = format!("/plugins/{id}/secrets/PANEL_TOKEN");
        call(&app, "PUT", &uri, put(SENTINEL), None).await;
        let (_, v) = call(&app, "GET", &format!("/plugins/{id}/secrets"), vec![], None).await;
        let old_id = v["secrets"][0]["key_id"].as_str().unwrap().to_string();
        // Step 1: add the new key at the end (it becomes active), keep the old.
        let key_b = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";
        with_key(&mut st, &format!("{KEY_A}\n{key_b}"));
        let app = router(st.clone());
        // Step 2: rewrap.
        let (status, r) = call(&app, "POST", "/admin/plugins/secrets/rewrap", vec![], None).await;
        assert_eq!(status, StatusCode::OK, "{r}");
        assert_eq!(r["rewrapped"], 1);
        let (_, v) = call(&app, "GET", &format!("/plugins/{id}/secrets"), vec![], None).await;
        let new_id = v["secrets"][0]["key_id"].as_str().unwrap().to_string();
        assert_ne!(old_id, new_id);
        assert_eq!(v["secrets"][0]["status"], "ok");
        // Rewrapping again is a no-op.
        let (_, r) = call(&app, "POST", "/admin/plugins/secrets/rewrap", vec![], None).await;
        assert_eq!(r["rewrapped"], 0);
        // Step 3 done too early on a node that never rewrapped: only the old key left.
        let mut early = st.clone();
        with_key(&mut early, KEY_A);
        let (_, v) = call(
            &router(early),
            "GET",
            &format!("/plugins/{id}/secrets"),
            vec![],
            None,
        )
        .await;
        assert_eq!(
            v["secrets"][0]["status"],
            format!("held: key {new_id} missing")
        );
        // The key listing shows ids only.
        let (_, k) = call(&app, "GET", "/admin/plugins/secrets/keys", vec![], None).await;
        assert!(!k.to_string().contains(key_b));
    }

    #[tokio::test]
    async fn under_ha_a_secret_is_replicated_as_ciphertext_only() {
        use base64::Engine;
        let (mut st, dir) = ha_state().await;
        with_key(&mut st, KEY_A);
        let app = router(st.clone());
        let id = installed(&app).await;
        let uri = format!("/plugins/{id}/secrets/PANEL_TOKEN");
        let (status, v) = call(&app, "PUT", &uri, put(SENTINEL), None).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        let stored = st.store.get_secret(&id, "PANEL_TOKEN").unwrap().unwrap();
        assert!(!stored.sealed.ciphertext.contains(SENTINEL));
        // A snapshot built from the state machine holds ciphertext only.
        let snap = serde_json::to_string(&st.store.snapshot().unwrap()).unwrap();
        assert!(!snap.contains(SENTINEL));
        // Neither the database files nor the Raft log hold the value or its base64.
        let b64 = base64::engine::general_purpose::STANDARD.encode(SENTINEL);
        for file in walk(dir.path()) {
            let bytes = std::fs::read(&file).unwrap_or_default();
            for needle in [SENTINEL.as_bytes(), b64.as_bytes()] {
                assert!(
                    !bytes.windows(needle.len()).any(|w| w == needle),
                    "plaintext found in {}",
                    file.display()
                );
            }
        }
        // Delete goes through the log too.
        let (status, _) = call(&app, "DELETE", &uri, vec![], None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(st.store.get_secret(&id, "PANEL_TOKEN").unwrap().is_none());
    }
    #[tokio::test]
    async fn under_ha_secret_changes_wait_for_every_member_to_support_plugins() {
        let (mut st, _d) = ha_state().await;
        with_key(&mut st, KEY_A);
        let app = router(st.clone());
        let id = installed(&app).await;
        let uri = format!("/plugins/{id}/secrets/PANEL_TOKEN");
        let (status, v) = call(&app, "PUT", &uri, put(SENTINEL), None).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        // A second member that does not answer (an old build, or down) closes the gate for
        // changes, not for revocations.
        let ha = st.ha.clone().unwrap();
        ha.raft
            .add_learner(2, openraft::BasicNode::new("127.0.0.1:1"), false)
            .await
            .unwrap();
        ha.raft
            .wait(Some(Duration::from_secs(10)))
            .metrics(
                |m| m.membership_config.membership().nodes().count() == 2,
                "the learner is a member",
            )
            .await
            .unwrap();
        let (status, v) = call(&app, "PUT", &uri, put(SENTINEL), None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{v}");
        // Revoking is never held up by a silent member (#344).
        let (status, v) = call(&app, "POST", "/admin/plugins/secrets/rewrap", vec![], None).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        let (status, v) = call(&app, "DELETE", &uri, vec![], None).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{v}");
        assert!(st.store.get_secret(&id, "PANEL_TOKEN").unwrap().is_none());
    }

    #[tokio::test]
    async fn an_install_whose_module_was_deleted_meanwhile_gets_it_back() {
        let (st, _d) = ha_state().await;
        let ha = st.ha.clone().unwrap();
        let m = module(CAPS);
        let sha = wayhouse_plugin_host::inspect(&m).unwrap().sha256;
        assert!(st.store.get_blob(&sha).unwrap().is_none());
        restore_blob_after_commit(&st.store, &ha, &sha, Bytes::from(m.clone()))
            .await
            .unwrap();
        assert_eq!(st.store.get_blob(&sha).unwrap().unwrap(), m);
        // With the module present again there is nothing to do.
        restore_blob_after_commit(&st.store, &ha, &sha, Bytes::from(m))
            .await
            .unwrap();
    }

    #[derive(Clone, Default)]
    struct Capture(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Capture {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
        type Writer = Capture;
        fn make_writer(&'a self) -> Capture {
            self.clone()
        }
    }

    #[tokio::test]
    async fn trace_level_logs_never_carry_the_secret_but_audit_the_change() {
        let cap = Capture::default();
        let sub = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(cap.clone())
            .with_ansi(false)
            .finish();
        let _guard = tracing::subscriber::set_default(sub);
        let (mut st, _d) = state(None);
        with_key(&mut st, KEY_A);
        let app = router(st);
        let id = installed(&app).await;
        let uri = format!("/plugins/{id}/secrets/PANEL_TOKEN");
        call(&app, "PUT", &uri, put(SENTINEL), None).await;
        call(
            &app,
            "PUT",
            &uri,
            format!(r#"{{"value":"{SENTINEL}","bad":1}}"#).into_bytes(),
            None,
        )
        .await;
        call(&app, "DELETE", &uri, vec![], None).await;
        let logs = String::from_utf8(cap.0.lock().unwrap().clone()).unwrap();
        assert!(!logs.contains(SENTINEL), "{logs}");
        assert!(logs.contains("plugin secret changed"), "{logs}");
    }
    #[tokio::test]
    async fn the_route_overlay_lists_enabled_installs_routes_with_their_owner() {
        let caps = r#"{"triggers":{"on_timer":true},"tick_interval_secs":30,"log":true,"routes":{"hosts":["*.mc.example.com"],"backends":["10.0.0.0/16"],"max_entries":4}}"#;
        let (st, _d) = state(None);
        let store = st.store.clone();
        let app = router(st);
        let sha = upload(&app, &module(caps)).await;
        let (status, rec) = call(&app, "POST", "/plugins", install_body(&sha, caps), None).await;
        assert_eq!(status, StatusCode::CREATED, "{rec}");
        let id = rec["id"].as_str().unwrap().to_string();
        let set = [wayhouse_plugin_host::RouteEntry {
            host: "a.mc.example.com".into(),
            backend: "10.0.1.1:25565".into(),
            kind: wayhouse_plugin_host::routes::RouteKind::default(),
        }];
        store
            .commit_state_routes(&id, 0, &std::collections::BTreeMap::new(), Some(&set))
            .unwrap();
        let (status, v) = call(&app, "GET", "/plugin-routes", vec![], None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(v["routes"][0]["host"], "a.mc.example.com");
        assert_eq!(v["routes"][0]["owner"], format!("plugin:{id}"));
        assert_eq!(v["routes"][0]["plugin"], "demo");
        call(
            &app,
            "POST",
            &format!("/plugins/{id}/disable"),
            vec![],
            None,
        )
        .await;
        let (_, v) = call(&app, "GET", "/plugin-routes", vec![], None).await;
        assert!(v["routes"].as_array().unwrap().is_empty());
    }

    // ---- the plugins file (P6) ----

    use super::super::declared::{caps_hash, Reconciler, FILE_ACTOR};

    /// The hash the dry run would print for `bound_module` with this panel.
    fn panel_hash(panel: &str) -> String {
        let caps = format!(r#"{{"log":true,"http":{{"hosts":[{{"host":"{panel}"}}]}}}}"#);
        caps_hash(&Capabilities::parse(caps.as_bytes()).unwrap())
    }

    fn file_text(sha: &str, panel: &str, enabled: bool) -> String {
        format!(
            "plugins:\n  - name: bound\n    sha256: {sha}\n    enabled: {enabled}\n    approved_sha256: {}\n    config: {{ panel: {panel} }}\n",
            panel_hash(panel)
        )
    }

    #[tokio::test]
    async fn the_plugins_file_creates_updates_and_removes_only_what_it_owns() {
        let (st, dir) = state(None);
        let app = router(st.clone());
        let sha = upload(&app, &bound_module()).await;
        let path = dir.path().join("plugins.yaml");
        let rec = Reconciler::new(st.clone(), path.clone());

        // Create, then a second run is a no-op.
        std::fs::write(&path, file_text(&sha, "p.example", true)).unwrap();
        let rows = rec.reconcile().await.unwrap();
        assert_eq!(
            (rows[0].action, rows[0].error.as_deref()),
            ("create", None),
            "{rows:?}"
        );
        let installs = st.store.list().unwrap();
        assert_eq!(installs.len(), 1);
        assert_eq!(installs[0].created_by.as_deref(), Some(FILE_ACTOR));
        let id = installs[0].id.clone();
        assert_eq!(rec.reconcile().await.unwrap()[0].action, "unchanged");

        // The API cannot change a managed install; secrets-style routes stay open.
        let (status, v) = put_config(&app, &id, r#"{"config":{"panel":"q.example"}}"#).await;
        assert_eq!(
            (status, v["reason"].as_str()),
            (StatusCode::CONFLICT, Some("managed_by_file"))
        );
        for (m, u) in [
            ("POST", format!("/plugins/{id}/disable")),
            ("DELETE", format!("/plugins/{id}")),
        ] {
            let (status, v) = call(&app, m, &u, Vec::new(), None).await;
            assert_eq!(
                (status, v["reason"].as_str()),
                (StatusCode::CONFLICT, Some("managed_by_file")),
                "{m} {u}"
            );
        }
        assert_eq!(st.store.list().unwrap().len(), 1);

        // A config that moves the capabilities, with its new hash, and a disable.
        std::fs::write(&path, file_text(&sha, "q.example", false)).unwrap();
        let rows = rec.reconcile().await.unwrap();
        assert_eq!(
            (rows[0].action, rows[0].error.as_deref()),
            ("update", None),
            "{rows:?}"
        );
        let now = st.store.get(&id).unwrap().unwrap();
        assert_eq!(now.config["panel"], "q.example");
        assert!(!now.enabled);
        assert_eq!(
            now.approved.http.as_ref().unwrap().hosts[0].host,
            "q.example"
        );

        // A wrong hash changes nothing and names the right one.
        let bad = file_text(&sha, "r.example", true)
            .replace(&panel_hash("r.example"), &panel_hash("q.example"));
        std::fs::write(&path, bad).unwrap();
        let rows = rec.reconcile().await.unwrap();
        assert_eq!(rows[0].action, "refused");
        assert_eq!(
            rows[0].effective_sha256.as_deref(),
            Some(panel_hash("r.example").as_str())
        );
        assert_eq!(
            st.store.get(&id).unwrap().unwrap().config["panel"],
            "q.example"
        );

        // A broken file changes nothing, including no removals.
        std::fs::write(&path, "plugins: [ not yaml").unwrap();
        assert!(rec.reconcile().await.is_err());
        assert_eq!(st.store.list().unwrap().len(), 1);

        // An install made through the API is never touched, even by a clashing name.
        let (status, ui) = call(&app, "POST", "/plugins", format!(r#"{{"name":"mine","sha256":"{sha}","approved":{PANEL_CAPS},"config":{{"panel":"p.example"}}}}"#).into_bytes(), None).await;
        assert_eq!(status, StatusCode::CREATED, "{ui}");
        std::fs::write(&path, "plugins: []").unwrap();
        let rows = rec.reconcile().await.unwrap();
        assert_eq!(rows[0].action, "remove");
        let left = st.store.list().unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].name, "mine");
        std::fs::write(
            &path,
            file_text(&sha, "p.example", true).replace("name: bound", "name: mine"),
        )
        .unwrap();
        assert_eq!(rec.reconcile().await.unwrap()[0].action, "refused");
        assert_eq!(st.store.list().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_module_that_is_not_stored_is_refused_by_the_file() {
        let (st, dir) = state(None);
        let path = dir.path().join("plugins.yaml");
        let missing = "c".repeat(64);
        std::fs::write(&path, file_text(&missing, "p.example", true)).unwrap();
        let rows = Reconciler::new(st.clone(), path).reconcile().await.unwrap();
        assert_eq!(rows[0].action, "refused");
        assert!(st.store.list().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_dry_run_endpoint_shows_the_plan_and_changes_nothing() {
        let (st, dir) = state(None);
        let app = router(st.clone());
        let sha = upload(&app, &bound_module()).await;
        let path = dir.path().join("plugins.yaml");
        std::fs::write(&path, file_text(&sha, "p.example", true)).unwrap();
        let rec = Reconciler::new(st.clone(), path.clone());
        let plan = super::super::declared::router(rec, &None);
        let (status, v) = call(&plan, "GET", "/plugins/file/plan", Vec::new(), None).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!(v["applied"], false);
        assert_eq!(v["plugins"][0]["action"], "create");
        assert!(st.store.list().unwrap().is_empty());
        std::fs::write(&path, "plugins: [ broken").unwrap();
        let (status, _) = call(&plan, "GET", "/plugins/file/plan", Vec::new(), None).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn the_file_actor_name_cannot_be_claimed_over_http() {
        let (st, _d) = state(None);
        let app = router(st.clone());
        let sha = upload(&app, &bound_module()).await;
        let body = format!(
            r#"{{"name":"mine","sha256":"{sha}","approved":{PANEL_CAPS},"config":{{"panel":"p.example"}}}}"#
        );
        let req = Request::builder()
            .method("POST")
            .uri("/plugins")
            .header("content-type", "application/json")
            .header("x-actor", FILE_ACTOR)
            .header(super::super::declared::FILE_HEADER, "guess")
            .body(Body::from(body))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let made = st.store.list().unwrap();
        assert_eq!(made[0].created_by.as_deref(), Some("api:plugins-file"));
        // So it is not the file's, and the API can still delete it.
        let (status, _) = call(
            &app,
            "DELETE",
            &format!("/plugins/{}", made[0].id),
            Vec::new(),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
}
