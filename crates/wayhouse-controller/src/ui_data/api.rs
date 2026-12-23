//! `/ui/*`: the controller side of the web UI's stored data. Viewers read and operators write
//! through the UI backend, which holds the controller token; the controller itself only checks
//! the bearer token.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{OriginalUri, Path, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{middleware, Json, Router};
use serde_json::{json, Value};

use super::{Applied, Kind, UiOp, UiStore};
use crate::ha::client::{forward_to_current_leader, propose_write_as, ForwardHeaders};
use crate::ha::{HaHandle, WriteRequest, WriteResponse};

#[derive(Clone)]
pub struct UiState {
    pub store: UiStore,
    pub auth_token: crate::Token,
    /// `Some` under HA: writes go through Raft and `store` is the state machine's.
    pub ha: Option<Arc<HaHandle>>,
    /// Seals cluster secrets (the same key file as plugin secrets); empty without a key.
    pub keyring: wayhouse_secrets::KeyringHandle,
}

pub(crate) fn err(status: StatusCode, msg: impl std::fmt::Display) -> Response {
    (status, Json(json!({ "error": msg.to_string() }))).into_response()
}

pub(crate) fn internal(e: impl std::fmt::Display) -> Response {
    tracing::error!(error = %e, "ui store failure");
    err(StatusCode::INTERNAL_SERVER_ERROR, "ui store failure")
}

/// The record as exported: a named kind carries its name in the body.
fn exported(kind: Kind, name: &str, mut v: Value) -> Value {
    if !kind_is_single(kind) {
        if let Some(o) = v.as_object_mut() {
            o.insert("name".into(), name.into());
            // A dashboard that predates revisions reads as revision 0.
            if kind == Kind::Dashboard {
                o.entry("revision").or_insert(0.into());
            }
        }
    }
    v
}

fn kind_is_single(kind: Kind) -> bool {
    matches!(kind, Kind::FormLayout | Kind::Defaults)
}

pub fn router(state: UiState) -> Router {
    let mut r = Router::new();
    for (base, kind) in [
        ("/ui/dashboards", Kind::Dashboard),
        ("/ui/themes", Kind::Theme),
        ("/ui/filters", Kind::SavedFilter),
        ("/ui/node-tags", Kind::NodeTags),
    ] {
        r = r
            .route(
                base,
                get(move |State(st): State<UiState>| async move { list(&st, kind) }),
            )
            .route(
                &format!("{base}/{{name}}"),
                get(
                    move |State(st): State<UiState>, Path(name): Path<String>| async move {
                        read_one(&st, kind, &name)
                    },
                )
                .put(
                    move |State(st): State<UiState>,
                          OriginalUri(uri): OriginalUri,
                          headers: HeaderMap,
                          Path(name): Path<String>,
                          body: Bytes| async move {
                        put_one(&st, kind, name, uri.path(), &headers, body).await
                    },
                )
                .delete(
                    move |State(st): State<UiState>,
                          OriginalUri(uri): OriginalUri,
                          headers: HeaderMap,
                          Path(name): Path<String>| async move {
                        delete_one(&st, kind, name, uri.path(), &headers).await
                    },
                ),
            );
    }
    r = r.route(
        "/ui/dashboards/{name}/rename",
        axum::routing::post(
            |State(st): State<UiState>,
             OriginalUri(uri): OriginalUri,
             headers: HeaderMap,
             Path(name): Path<String>,
             body: Bytes| async move {
                rename_dashboard(&st, name, uri.path(), &headers, body).await
            },
        ),
    );
    for (path, kind) in [
        ("/ui/layout", Kind::FormLayout),
        ("/ui/defaults", Kind::Defaults),
    ] {
        r = r.route(
            path,
            get(move |State(st): State<UiState>| async move { read_one(&st, kind, "") })
                .put(
                    move |State(st): State<UiState>, headers: HeaderMap, body: Bytes| async move {
                        put_one(&st, kind, String::new(), path, &headers, body).await
                    },
                )
                .delete(
                    move |State(st): State<UiState>, headers: HeaderMap| async move {
                        delete_one(&st, kind, String::new(), path, &headers).await
                    },
                ),
        );
    }
    r = r
        .route(
            "/ui/sessions",
            axum::routing::delete(
                |State(st): State<UiState>,
                 OriginalUri(uri): OriginalUri,
                 headers: HeaderMap,
                 axum::extract::Query(q): axum::extract::Query<UserQuery>| async move {
                    let target = uri.path_and_query().map_or(uri.path(), |p| p.as_str());
                    delete_user_sessions(&st, &q.username, target, &headers).await
                },
            ),
        )
        .route(
            "/ui/sessions/{name}",
            get(
                |State(st): State<UiState>, Path(name): Path<String>| async move {
                    read_session(&st, &name)
                },
            )
            .put(
                |State(st): State<UiState>,
                 OriginalUri(uri): OriginalUri,
                 headers: HeaderMap,
                 Path(name): Path<String>,
                 axum::extract::Query(q): axum::extract::Query<
                    std::collections::HashMap<String, String>,
                >,
                 body: Bytes| async move {
                    // The query goes along when a follower forwards the write: it holds `cap`.
                    let target = uri.path_and_query().map_or(uri.path(), |p| p.as_str());
                    create_session(
                        &st,
                        name,
                        q.get("cap").map(String::as_str),
                        target,
                        &headers,
                        body,
                    )
                    .await
                },
            )
            .delete(
                |State(st): State<UiState>,
                 OriginalUri(uri): OriginalUri,
                 headers: HeaderMap,
                 Path(name): Path<String>| async move {
                    delete_one(&st, Kind::UiSession, name, uri.path(), &headers).await
                },
            ),
        )
        .route(
            "/ui/sessions/{name}/touch",
            axum::routing::post(
                |State(st): State<UiState>,
                 OriginalUri(uri): OriginalUri,
                 headers: HeaderMap,
                 Path(name): Path<String>| async move {
                    let now = unix_now();
                    let op = UiOp::SessionTouch {
                        name,
                        last_seen: now,
                        now,
                    };
                    write(
                        &st,
                        op,
                        Method::POST,
                        uri.path(),
                        &headers,
                        Bytes::new(),
                        || StatusCode::NO_CONTENT.into_response(),
                    )
                    .await
                },
            ),
        )
        .route(
            "/secrets",
            get(|State(st): State<UiState>| async move { list_secrets(&st) }),
        )
        .route(
            "/secrets/rewrap",
            axum::routing::post(|State(st): State<UiState>, headers: HeaderMap| async move {
                rewrap_secrets(&st, &headers).await
            }),
        )
        .route(
            "/secrets/{name}",
            axum::routing::put(
                |State(st): State<UiState>,
                 headers: HeaderMap,
                 Path(name): Path<String>,
                 body: Bytes| async move { put_secret(&st, name, &headers, body).await },
            )
            .delete(
                |State(st): State<UiState>,
                 OriginalUri(uri): OriginalUri,
                 headers: HeaderMap,
                 Path(name): Path<String>| async move {
                    delete_secret(&st, name, uri.path(), &headers).await
                },
            ),
        )
        .route(
            "/secrets/{name}/sealed",
            get(
                |State(st): State<UiState>, Path(name): Path<String>| async move {
                    read_sealed(&st, &name)
                },
            ),
        )
        .route(
            "/features",
            get(|State(st): State<UiState>| async move { flags(&st) }),
        )
        .route(
            "/features/overrides",
            get(|State(st): State<UiState>| async move { list(&st, Kind::FeatureOverride) }),
        )
        .route(
            "/features/overrides/{name}",
            axum::routing::put(
                |State(st): State<UiState>,
                 OriginalUri(uri): OriginalUri,
                 headers: HeaderMap,
                 Path(name): Path<String>,
                 body: Bytes| async move {
                    put_override(&st, name, uri.path(), &headers, body).await
                },
            )
            .delete(
                |State(st): State<UiState>,
                 OriginalUri(uri): OriginalUri,
                 headers: HeaderMap,
                 Path(name): Path<String>| async move {
                    delete_override(&st, name, uri.path(), &headers).await
                },
            ),
        );
    r.route_layer(middleware::from_fn_with_state(
        wayhouse_http::server::BearerAuth::maybe_rotating(state.auth_token.clone()),
        wayhouse_http::server::require_bearer,
    ))
    .with_state(state)
}

fn list(st: &UiState, kind: Kind) -> Response {
    match st.store.list(kind) {
        Ok(items) => {
            let items: Vec<Value> = items
                .into_iter()
                .map(|(n, v)| exported(kind, &n, v))
                .collect();
            Json(json!({ "items": items })).into_response()
        }
        Err(e) => internal(e),
    }
}

pub(crate) fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// `GET /features`: the controller's flags with the overrides in force, and `proxy_flags`,
/// the proxy flags as the fleet sees them (default and override; the config value is the
/// UI's to overlay, each node's build decides `available`).
fn flags(st: &UiState) -> Response {
    match crate::features::active(&st.store, now()) {
        Ok(o) => Json(json!({
            "flags": crate::features::effective(&o),
            "proxy_flags": crate::features::fleet_view(&o),
        }))
        .into_response(),
        Err(e) => internal(e),
    }
}

/// The body of `PUT /features/overrides/{name}`.
#[derive(serde::Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct OverrideBody {
    /// The value to force.
    value: bool,
    /// Why, for the audit trail.
    #[schema(example = "incident 4711: stop new backend writes")]
    reason: String,
    /// When the override ends, Unix seconds.
    expires_at: Option<u64>,
    /// Seconds from now; the controller stamps `expires_at` itself. Exclusive with `expires_at`.
    #[schema(example = 3600)]
    ttl_secs: Option<u64>,
}

/// `PUT /features/overrides/{name}`: `{value, reason, expires_at? | ttl_secs?}`; the actor is the
/// `X-Actor` header the UI backend sets, the time is the controller's.
async fn put_override(
    st: &UiState,
    name: String,
    path: &str,
    headers: &HeaderMap,
    body: Bytes,
) -> Response {
    let b: OverrideBody = match serde_json::from_slice(&body) {
        Ok(b) => b,
        Err(e) => return err(StatusCode::UNPROCESSABLE_ENTITY, e),
    };
    let set_at = now();
    let expires_at = match (b.expires_at, b.ttl_secs) {
        (Some(_), Some(_)) => {
            return err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "send expires_at or ttl_secs, not both",
            )
        }
        (_, Some(0)) => {
            return err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "ttl_secs must be positive",
            )
        }
        (_, Some(ttl)) => Some(set_at.saturating_add(ttl)),
        (e, None) => e,
    };
    if expires_at.is_some_and(|e| e <= set_at) {
        return err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "expires_at is already past",
        );
    }
    if let Err(why) = wayhouse_config::features::check_override(&name, b.value, set_at, expires_at)
    {
        return err(StatusCode::UNPROCESSABLE_ENTITY, why);
    }
    let mut value = json!({ "value": b.value, "reason": b.reason, "set_at": set_at });
    if let Some(e) = expires_at {
        value["expires_at"] = e.into();
    }
    let actor = actor(headers);
    if let Some(a) = &actor {
        value["actor"] = a.as_str().into();
    }
    let reply = exported(Kind::FeatureOverride, &name, value.clone());
    let audit = (name.clone(), b.value, b.reason, expires_at);
    let op = UiOp::Put {
        kind: Kind::FeatureOverride,
        name,
        value,
    };
    write(st, op, Method::PUT, path, headers, body, move || {
        let (flag, on, reason, expires_at) = audit;
        tracing::warn!(%flag, value = on, ?reason, ?expires_at, actor = ?actor.as_deref().unwrap_or("-"), "feature override set");
        Json(reply).into_response()
    })
    .await
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SecretBody {
    value: String,
}

/// `GET /secrets`: what is stored, by name, with when and under which key. Never a value and
/// never the ciphertext.
fn list_secrets(st: &UiState) -> Response {
    match st.store.list(Kind::ClusterSecret) {
        Ok(items) => {
            let items: Vec<Value> = items
                .into_iter()
                .map(|(name, v)| {
                    let mut out =
                        json!({ "name": name, "key_id": v["key_id"], "set_at": v["set_at"] });
                    if let Some(r) = v.get("rev") {
                        out["rev"] = r.clone();
                    }
                    if let Some(a) = v.get("actor") {
                        out["actor"] = a.clone();
                    }
                    out
                })
                .collect();
            Json(json!({ "items": items })).into_response()
        }
        Err(e) => internal(e),
    }
}

/// `GET /secrets/{name}/sealed`: the ciphertext a proxy opens with its own key file. The
/// controller token gates it, like every route here.
fn read_sealed(st: &UiState, name: &str) -> Response {
    match st.store.get(Kind::ClusterSecret, name) {
        Ok(Some(v)) => {
            let mut out = json!({
                "key_id": v["key_id"], "nonce": v["nonce"], "ciphertext": v["ciphertext"]
            });
            if let Some(r) = v.get("rev") {
                out["rev"] = r.clone();
            }
            Json(out).into_response()
        }
        Ok(None) => err(StatusCode::NOT_FOUND, "no such secret"),
        Err(e) => internal(e),
    }
}

/// `PUT /secrets/{name}` with `{"value": "..."}`: seals the value here and replicates only the
/// ciphertext. Under HA the entry reaches the leader over the peer channel as ciphertext, so the
/// request that carried the value is never forwarded.
async fn put_secret(st: &UiState, name: String, headers: &HeaderMap, body: Bytes) -> Response {
    use wayhouse_secrets::SealError;
    // Never the parser's message: it can quote the submitted text.
    let Ok(parsed) = serde_json::from_slice::<SecretBody>(&body) else {
        return err(
            StatusCode::BAD_REQUEST,
            "the body must be {\"value\": \"...\"}",
        );
    };
    let value = zeroize::Zeroizing::new(parsed.value.into_bytes());
    let current = match st.store.get(Kind::ClusterSecret, &name) {
        Ok(v) => v.and_then(|v| v["rev"].as_u64()).unwrap_or(0),
        Err(e) => return internal(e),
    };
    let rev = wayhouse_secrets::next_rev(current, now());
    let sealed = match st.keyring.current().seal_cluster_rev(&name, &value, rev) {
        Ok(s) => s,
        Err(SealError::NoKey) => {
            return err(
                StatusCode::CONFLICT,
                "no secret key configured on this controller (--secret-key-file)",
            )
        }
        Err(SealError::Size) => {
            return err(
                StatusCode::BAD_REQUEST,
                format!(
                    "a secret must be {} to {} bytes",
                    wayhouse_secrets::MIN_SECRET_BYTES,
                    wayhouse_secrets::MAX_SECRET_BYTES
                ),
            )
        }
        Err(e @ SealError::Name) => return err(StatusCode::BAD_REQUEST, e.to_string()),
    };
    drop(value);
    let (set_at, who) = (now(), actor(headers));
    let mut record = json!({
        "key_id": sealed.key_id, "nonce": sealed.nonce, "ciphertext": sealed.ciphertext, "set_at": set_at,
        "rev": rev
    });
    if let Some(a) = &who {
        record["actor"] = a.as_str().into();
    }
    let key_id = sealed.key_id;
    let active_id = key_id.clone();
    let op = UiOp::Put {
        kind: Kind::ClusterSecret,
        name: name.clone(),
        value: record,
    };
    let done = move || {
        tracing::warn!(secret = %name, %key_id, actor = ?who.as_deref().unwrap_or("-"), "cluster secret set");
        Json(json!({ "name": name, "set": true, "key_id": key_id, "set_at": set_at }))
            .into_response()
    };
    let Some(ha) = &st.ha else {
        return match st.store.apply_local(&op) {
            Ok(applied) => answer(&applied, done),
            Err(e) => internal(e),
        };
    };
    if let Err(why) = super::check_support(ha).await {
        return err(StatusCode::CONFLICT, why);
    }
    // As for a plugin secret: sealed under a key the other nodes and proxies may not hold yet.
    if let Err(why) = crate::plugins::peer::check_active_key(ha, &active_id).await {
        return err(
            StatusCode::CONFLICT,
            format!("every node needs the active key {active_id} first: {why}"),
        );
    }
    match crate::plugins::peer::propose_ciphertext(ha, WriteRequest::Ui(op)).await {
        Ok(WriteResponse::UiResult(applied)) => answer(&applied, done),
        Ok(other) => internal(format!("unexpected answer {other:?}")),
        Err(why) => err(StatusCode::SERVICE_UNAVAILABLE, why),
    }
}

/// `POST /secrets/rewrap`: re-encrypts every cluster secret under the active key (step 2 of a
/// rotation, next to `/admin/plugins/secrets/rewrap`). Refuses while a member lacks the active
/// key. A secret replaced meanwhile is skipped and reported.
async fn rewrap_secrets(st: &UiState, headers: &HeaderMap) -> Response {
    use crate::ui_data::Applied;
    let ring = st.keyring.current();
    let Some(active) = ring.active_id().map(str::to_string) else {
        return err(
            StatusCode::CONFLICT,
            "no secret key configured on this controller",
        );
    };
    if let Some(ha) = &st.ha {
        if let Err(why) = crate::plugins::peer::check_active_key(ha, &active).await {
            return err(
                StatusCode::CONFLICT,
                format!("every node needs the active key {active} first: {why}"),
            );
        }
        // The entry is a `UiOp` a level-4 member cannot decode.
        if let Err(why) = super::check_support(ha).await {
            return err(StatusCode::CONFLICT, why);
        }
    }
    let stored = match st.store.list(Kind::ClusterSecret) {
        Ok(a) => a,
        Err(e) => return internal(e),
    };
    let (mut rewrapped, mut skipped, mut unreadable) = (0, Vec::new(), Vec::new());
    // Whatever happens in the loop, the entries already rewrapped are logged below.
    let failed: Option<Response> = async {
        for (name, mut record) in stored {
            // Under the active key already and carrying a revision: nothing to do. An entry
            // from before revisions is sealed again even then, so every secret ends in format 3.
            if record["key_id"].as_str() == Some(active.as_str()) && record["rev"].is_u64() {
                continue;
            }
            let Ok(old) = serde_json::from_value::<wayhouse_secrets::Sealed>(record.clone()) else {
                unreadable.push(name);
                continue;
            };
            let Ok(value) = ring.open_cluster(&name, &old) else {
                unreadable.push(name);
                continue;
            };
            let rev = wayhouse_secrets::next_rev(old.rev.unwrap_or(0), now());
            let Ok(new) = ring.seal_cluster_rev(&name, value.expose(), rev) else {
                unreadable.push(name);
                continue;
            };
            record["key_id"] = new.key_id.into();
            record["nonce"] = new.nonce.into();
            record["ciphertext"] = new.ciphertext.into();
            record["rev"] = rev.into();
            let op = UiOp::RewrapSecret {
                name: name.clone(),
                from_nonce: old.nonce,
                value: record,
            };
            let applied = match &st.ha {
                None => st.store.apply_local(&op).map_err(|e| e.to_string()),
                Some(ha) => {
                    match crate::plugins::peer::propose_ciphertext(ha, WriteRequest::Ui(op)).await {
                        Ok(WriteResponse::UiResult(a)) => Ok(a),
                        Ok(other) => return Some(internal(format!("unexpected answer {other:?}"))),
                        Err(why) => return Some(err(StatusCode::SERVICE_UNAVAILABLE, why)),
                    }
                }
            };
            match applied {
                Ok(Applied::Done) => rewrapped += 1,
                Ok(Applied::Stale | Applied::NotFound) => skipped.push(name),
                Ok(other) => return Some(internal(format!("unexpected answer {other:?}"))),
                Err(e) => return Some(internal(e)),
            }
        }
        None
    }
    .await;
    if let (Some(ha), true) = (&st.ha, rewrapped > 0) {
        crate::plugins::peer::request_purge(ha);
    }
    tracing::warn!(
        actor = ?actor(headers).as_deref().unwrap_or("-"),
        rewrapped,
        skipped = skipped.len(),
        unreadable = unreadable.len(),
        key_id = %active,
        complete = failed.is_none(),
        "cluster secrets rewrapped"
    );
    if let Some(response) = failed {
        return response;
    }
    Json(json!({
        "rewrapped": rewrapped,
        "skipped": skipped,
        "unreadable": unreadable,
        "active_key_id": active,
    }))
    .into_response()
}

/// `DELETE /secrets/{name}`, with the audit line and, under HA, a log purge so the superseded
/// ciphertext does not linger.
async fn delete_secret(st: &UiState, name: String, path: &str, headers: &HeaderMap) -> Response {
    let who = actor(headers);
    let secret = name.clone();
    let ha = st.ha.clone();
    let op = UiOp::Delete {
        kind: Kind::ClusterSecret,
        name,
    };
    write(st, op, Method::DELETE, path, headers, Bytes::new(), move || {
        tracing::warn!(%secret, actor = ?who.as_deref().unwrap_or("-"), "cluster secret deleted");
        if let Some(ha) = &ha {
            crate::plugins::peer::request_purge(ha);
        }
        StatusCode::NO_CONTENT.into_response()
    })
    .await
}

pub(crate) fn actor(headers: &HeaderMap) -> Option<String> {
    headers
        .get("x-actor")
        .and_then(|v| v.to_str().ok())
        // Bounded like the plugin API's: a caller cannot park a huge string in the audit trail.
        .map(|s| s.chars().take(128).collect())
}

/// `DELETE /features/overrides/{name}`, with the audit line.
async fn delete_override(st: &UiState, name: String, path: &str, headers: &HeaderMap) -> Response {
    let who = actor(headers);
    let flag = name.clone();
    let op = UiOp::Delete {
        kind: Kind::FeatureOverride,
        name,
    };
    write(st, op, Method::DELETE, path, headers, Bytes::new(), move || {
        tracing::warn!(%flag, actor = ?who.as_deref().unwrap_or("-"), "feature override deleted");
        StatusCode::NO_CONTENT.into_response()
    })
    .await
}

fn read_one(st: &UiState, kind: Kind, name: &str) -> Response {
    match st.store.get(kind, name) {
        Ok(Some(v)) => Json(exported(kind, name, v)).into_response(),
        // No deployment defaults set reads as an empty object; everything else is absent.
        Ok(None) if kind == Kind::Defaults => Json(json!({})).into_response(),
        Ok(None) => err(StatusCode::NOT_FOUND, "no such record"),
        Err(e) => internal(e),
    }
}

async fn put_one(
    st: &UiState,
    kind: Kind,
    name: String,
    path: &str,
    headers: &HeaderMap,
    body: Bytes,
) -> Response {
    let Ok(mut value) = serde_json::from_slice::<Value>(&body) else {
        return err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the body is not valid JSON",
        );
    };
    // The path names the record, whatever the body says.
    if !kind_is_single(kind) {
        if let Some(o) = value.as_object_mut() {
            o.insert("name".into(), name.clone().into());
        }
    }
    // Like the colour maths below, a saved filter's shape is checked here, on the node that takes
    // the request, so that replicas apply every entry alike whatever build they run.
    if kind == Kind::SavedFilter {
        if let Err(why) = super::check_saved_filter(&value) {
            return err(StatusCode::UNPROCESSABLE_ENTITY, why);
        }
    }
    // The colour maths runs here, on the node that takes the request, and not when replicas
    // apply the entry (see `contrast`). A shape error is left to the usual validation.
    if kind == Kind::Theme && super::validate(kind, &name, &value).is_ok() {
        if let Err(failures) = super::contrast::check_record(&value) {
            let first = failures
                .first()
                .map(|f| f.message.clone())
                .unwrap_or_default();
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "error": first, "failures": failures })),
            )
                .into_response();
        }
    }
    let mut reply = exported(kind, &name, value.clone());
    if kind == Kind::Dashboard {
        // A save that named its revision was applied only if that was the stored one, so the new
        // one is known without a read; an import without one gets none (read it back).
        match value.get("revision").and_then(Value::as_u64) {
            Some(r) => reply["revision"] = (r + 1).into(),
            None => {
                reply.as_object_mut().map(|o| o.remove("revision"));
            }
        }
    }
    let op = UiOp::Put { kind, name, value };
    write(st, op, Method::PUT, path, headers, body, move || {
        Json(reply).into_response()
    })
    .await
}

/// `POST /ui/dashboards/{name}/rename` with `{"to": "new name", "revision"?: N}`; answers
/// `{"name"}`.
async fn rename_dashboard(
    st: &UiState,
    from: String,
    path: &str,
    headers: &HeaderMap,
    body: Bytes,
) -> Response {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Body {
        to: String,
        revision: Option<u64>,
    }
    let Ok(b) = serde_json::from_slice::<Body>(&body) else {
        return err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the body must be {\"to\": name} with an optional revision",
        );
    };
    let to = b.to.clone();
    let op = UiOp::RenameDashboard {
        from,
        to: b.to,
        revision: b.revision,
    };
    // Not a read-back: on a follower the write may not have reached this replica yet.
    write(st, op, Method::POST, path, headers, body, move || {
        Json(json!({ "name": to })).into_response()
    })
    .await
}

async fn delete_one(
    st: &UiState,
    kind: Kind,
    name: String,
    path: &str,
    headers: &HeaderMap,
) -> Response {
    let op = UiOp::Delete { kind, name };
    write(st, op, Method::DELETE, path, headers, Bytes::new(), || {
        StatusCode::NO_CONTENT.into_response()
    })
    .await
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// `GET /ui/sessions/{id hash}`: the session, unless it has expired (an expired one reads as
/// absent; it is removed when a later login needs the room).
fn read_session(st: &UiState, name: &str) -> Response {
    match st.store.get(Kind::UiSession, name) {
        Ok(Some(v)) if v["expires"].as_u64().is_some_and(|e| e > unix_now()) => {
            crate::enroll::no_store(Json(v).into_response())
        }
        Ok(_) => err(StatusCode::NOT_FOUND, "no such record"),
        Err(e) => internal(e),
    }
}

/// `PUT /ui/sessions/{id hash}?cap=N`: starts a session. The body is the record; the controller
/// stamps nothing, but judges expiry by its own clock.
async fn create_session(
    st: &UiState,
    name: String,
    cap: Option<&str>,
    path: &str,
    headers: &HeaderMap,
    body: Bytes,
) -> Response {
    let Ok(value) = serde_json::from_slice::<Value>(&body) else {
        return err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the body is not valid JSON",
        );
    };
    let cap = match cap.map(str::parse::<u32>) {
        None => 1000,
        Some(Ok(c)) if c >= 1 => c,
        Some(_) => {
            return err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "cap must be a whole number of 1 or more",
            )
        }
    };
    let op = UiOp::SessionCreate {
        name,
        value,
        cap,
        now: unix_now(),
    };
    // Under HA a follower forwards this request (path, query and body) to the leader, which
    // builds the op again with its own clock.
    write(st, op, Method::PUT, path, headers, body, || {
        StatusCode::NO_CONTENT.into_response()
    })
    .await
}

#[derive(serde::Deserialize)]
struct UserQuery {
    username: String,
}

/// `DELETE /ui/sessions?username=`: ends every session of one person, one `Delete` entry each.
/// Under HA it runs on the leader, so a session a follower has not applied yet is not missed.
async fn delete_user_sessions(
    st: &UiState,
    username: &str,
    target: &str,
    headers: &HeaderMap,
) -> Response {
    if username.is_empty() {
        return err(StatusCode::UNPROCESSABLE_ENTITY, "username is empty");
    }
    if let Some(ha) = &st.ha {
        if !ha.is_leader() {
            let forward = ForwardHeaders::from_headers(headers);
            if forward.forwarded {
                return err(StatusCode::SERVICE_UNAVAILABLE, "the leader changed; retry");
            }
            return forward_to_current_leader(ha, Method::DELETE, target, Bytes::new(), &forward)
                .await;
        }
        if ha.raft.ensure_linearizable().await.is_err() {
            return err(StatusCode::SERVICE_UNAVAILABLE, "the leader changed; retry");
        }
    }
    let records = match st.store.list(Kind::UiSession) {
        Ok(r) => r,
        Err(e) => return internal(e),
    };
    let mut ended = 0u32;
    for (name, record) in records {
        if record["username"] != username {
            continue;
        }
        let path = format!("/ui/sessions/{name}");
        let resp = delete_one(st, Kind::UiSession, name, &path, headers).await;
        match resp.status() {
            s if s.is_success() => ended += 1,
            // Signed out in the meantime.
            StatusCode::NOT_FOUND => {}
            _ => return resp,
        }
    }
    tracing::warn!(user = %username, ended, actor = ?actor(headers).as_deref().unwrap_or("-"), "sessions ended");
    Json(json!({ "ended": ended })).into_response()
}

fn answer(applied: &Applied, ok: impl FnOnce() -> Response) -> Response {
    match applied {
        Applied::Done => ok(),
        Applied::NotFound => err(StatusCode::NOT_FOUND, "no such record"),
        Applied::Invalid(why) => err(StatusCode::UNPROCESSABLE_ENTITY, why),
        Applied::Full(max) => err(
            StatusCode::CONFLICT,
            format!("already {max} records of this kind; delete one first"),
        ),
        // `code` lets the UI tell "someone saved since" from the other 409s without reading prose.
        Applied::Stale => (
            StatusCode::CONFLICT,
            Json(json!({
                "error": "the record changed since it was read; reload it and try again",
                "code": "stale",
            })),
        )
            .into_response(),
        Applied::Refused => err(StatusCode::UNAUTHORIZED, "invalid or expired code"),
        Applied::Exists => err(
            StatusCode::CONFLICT,
            "a record with that name already exists",
        ),
        Applied::Taken => err(StatusCode::CONFLICT, "that node id is already taken"),
        Applied::NonceUsed => err(
            StatusCode::FORBIDDEN,
            "this step-up assertion was already used",
        ),
        Applied::NameTaken => err(StatusCode::CONFLICT, "that name is already enrolled"),
        Applied::Replayed | Applied::Allocated(_) => {
            internal("a write was answered as a replay or a redeem")
        }
    }
}

/// Touching or ending a session this replica already stores. An unknown name is not exempt: a
/// touch of it would be an entry an old build cannot decode in the log during a rolling upgrade.
fn skips_upgrade_gate(st: &UiState, op: &UiOp) -> bool {
    let name = match op {
        UiOp::SessionTouch { name, .. } => name,
        UiOp::Delete {
            kind: Kind::UiSession,
            name,
        } => name,
        _ => return false,
    };
    matches!(st.store.get(Kind::UiSession, name), Ok(Some(_)))
}

async fn write(
    st: &UiState,
    op: UiOp,
    method: Method,
    path: &str,
    headers: &HeaderMap,
    body: Bytes,
    ok: impl FnOnce() -> Response + Send,
) -> Response {
    let Some(ha) = &st.ha else {
        return match st.store.apply_local(&op) {
            Ok(applied) => answer(&applied, ok),
            Err(e) => internal(e),
        };
    };
    // Touching or ending a session that exists needs no new decoder on any replica (the kind
    // already exists there), so one replica being down must not stop sign-outs and revokes. A
    // create still waits for every replica: see `docs/ui-data.md`.
    let gated = !skips_upgrade_gate(st, &op);
    if gated {
        if let Err(why) = super::check_support(ha).await {
            return err(StatusCode::CONFLICT, why);
        }
    }
    // A write that is invalid on every replica need not cost a log entry.
    let invalid = match &op {
        UiOp::Put { kind, name, value } => super::validate(*kind, name, value).err(),
        UiOp::SessionCreate { name, value, .. } => {
            super::validate(Kind::UiSession, name, value).err()
        }
        _ => None,
    };
    if let Some(why) = invalid {
        return err(StatusCode::UNPROCESSABLE_ENTITY, why);
    }
    let forward = ForwardHeaders::from_headers(headers);
    let text = String::from_utf8_lossy(&body).into_owned();
    propose_write_as(
        ha,
        WriteRequest::Ui(op),
        method,
        path,
        text,
        &forward,
        |resp| match resp {
            WriteResponse::UiResult(applied) => answer(&applied, ok),
            other => internal(format!("unexpected answer {other:?}")),
        },
    )
    .await
}

// ---- OpenAPI description ----
// The routes above are registered in loops and closures over a record kind, so the OpenAPI
// description is written as functions that are never called.

#[utoipa::path(
    get, path = "/ui/dashboards", tag = "Console records",
    summary = "List dashboards",
    description = "Every dashboard the console has saved, as `{\"items\": [...]}`; each item carries its `name`.",
    responses((status = 200, description = "The records.", body = RecordList))
)]
#[allow(dead_code)]
async fn dashboards_list() {}

#[utoipa::path(
    get, path = "/ui/dashboards/{name}", tag = "Console records",
    summary = "Read one dashboard",
    description = "The record named `name`, with the `name` added to the body.",
    params(("name" = String, Path, description = "The record's name, 1 to 64 characters without `/` or control characters.", example = "main")),
    responses(
        (status = 200, description = "The record.", body = serde_json::Value),
        (status = 404, description = "No such record.", body = crate::openapi::ErrorBody),
    )
)]
#[allow(dead_code)]
async fn dashboards_get() {}

#[utoipa::path(
    put, path = "/ui/dashboards/{name}", tag = "Console records",
    summary = "Create or replace a dashboard",
    description = "Stores the record under `name` (at most 100 records of this kind, 64 KiB each). A dashboard has `widgets` (a list of `id`, `width` from 1 to 12 and optional `settings`, at most 100), and optional `version` and `revision`. Saving with the `revision` you read fails with `409` and the code `stale` when someone saved since; the answer carries the next `revision`. Under HA a follower forwards the write to the leader.",
    params(("name" = String, Path, description = "The record's name, 1 to 64 characters without `/` or control characters.", example = "main")),
    request_body(content = serde_json::Value, content_type = "application/json", description = "The record."),
    responses(
        (status = 200, description = "Stored; the body is the record as the console reads it.", body = serde_json::Value),
        (status = 409, description = "The record changed since it was read (`code: stale`), the kind is full, or a cluster member runs an older build.", body = crate::openapi::ErrorBody),
        (status = 422, description = "The body is not valid JSON, or fails the checks for this kind.", body = crate::openapi::ErrorBody),
        (status = 503, description = "The cluster could not take the write.", body = crate::openapi::ErrorBody),
    )
)]
#[allow(dead_code)]
async fn dashboards_put() {}

#[utoipa::path(
    delete, path = "/ui/dashboards/{name}", tag = "Console records",
    summary = "Delete a dashboard",
    description = "Removes the record.",
    params(("name" = String, Path, description = "The record's name.", example = "main")),
    responses(
        (status = 204, description = "Deleted."),
        (status = 404, description = "No such record.", body = crate::openapi::ErrorBody),
        (status = 409, description = "A cluster member runs an older build.", body = crate::openapi::ErrorBody),
        (status = 503, description = "The cluster could not take the write.", body = crate::openapi::ErrorBody),
    )
)]
#[allow(dead_code)]
async fn dashboards_delete() {}

#[utoipa::path(
    get, path = "/ui/themes", tag = "Console records",
    summary = "List themes",
    description = "Every theme the console has saved, as `{\"items\": [...]}`; each item carries its `name`.",
    responses((status = 200, description = "The records.", body = RecordList))
)]
#[allow(dead_code)]
async fn themes_list() {}

#[utoipa::path(
    get, path = "/ui/themes/{name}", tag = "Console records",
    summary = "Read one theme",
    description = "The record named `name`, with the `name` added to the body.",
    params(("name" = String, Path, description = "The record's name, 1 to 64 characters without `/` or control characters.", example = "night")),
    responses(
        (status = 200, description = "The record.", body = serde_json::Value),
        (status = 404, description = "No such record.", body = crate::openapi::ErrorBody),
    )
)]
#[allow(dead_code)]
async fn themes_get() {}

#[utoipa::path(
    put, path = "/ui/themes/{name}", tag = "Console records",
    summary = "Create or replace a theme",
    description = "Stores the record under `name` (at most 50 records of this kind, 8 KiB each). A theme has a `base` (`light` or `dark`) and `tokens`, a map from a themable token to a colour written `#` and six hex digits. Only the console's themable tokens are accepted, a built-in theme name cannot be used, and a theme whose colours fail the contrast check is refused with `422` and a `failures` list. Under HA a follower forwards the write to the leader.",
    params(("name" = String, Path, description = "The record's name, 1 to 64 characters without `/` or control characters.", example = "night")),
    request_body(content = serde_json::Value, content_type = "application/json", description = "The record."),
    responses(
        (status = 200, description = "Stored; the body is the record as the console reads it.", body = serde_json::Value),
        (status = 409, description = "The record changed since it was read (`code: stale`), the kind is full, or a cluster member runs an older build.", body = crate::openapi::ErrorBody),
        (status = 422, description = "The body is not valid JSON, or fails the checks for this kind.", body = crate::openapi::ErrorBody),
        (status = 503, description = "The cluster could not take the write.", body = crate::openapi::ErrorBody),
    )
)]
#[allow(dead_code)]
async fn themes_put() {}

#[utoipa::path(
    delete, path = "/ui/themes/{name}", tag = "Console records",
    summary = "Delete a theme",
    description = "Removes the record.",
    params(("name" = String, Path, description = "The record's name.", example = "night")),
    responses(
        (status = 204, description = "Deleted."),
        (status = 404, description = "No such record.", body = crate::openapi::ErrorBody),
        (status = 409, description = "A cluster member runs an older build.", body = crate::openapi::ErrorBody),
        (status = 503, description = "The cluster could not take the write.", body = crate::openapi::ErrorBody),
    )
)]
#[allow(dead_code)]
async fn themes_delete() {}

#[utoipa::path(
    get, path = "/ui/filters", tag = "Console records",
    summary = "List saved filters",
    description = "Every saved filter the console has saved, as `{\"items\": [...]}`; each item carries its `name`.",
    responses((status = 200, description = "The records.", body = RecordList))
)]
#[allow(dead_code)]
async fn filters_list() {}

#[utoipa::path(
    get, path = "/ui/filters/{name}", tag = "Console records",
    summary = "Read one saved filter",
    description = "The record named `name`, with the `name` added to the body.",
    params(("name" = String, Path, description = "The record's name, 1 to 64 characters without `/` or control characters.", example = "slow-backends")),
    responses(
        (status = 200, description = "The record.", body = serde_json::Value),
        (status = 404, description = "No such record.", body = crate::openapi::ErrorBody),
    )
)]
#[allow(dead_code)]
async fn filters_get() {}

#[utoipa::path(
    put, path = "/ui/filters/{name}", tag = "Console records",
    summary = "Create or replace a saved filter",
    description = "Stores the record under `name` (at most 200 records of this kind, 4 KiB each). A saved filter is a JSON object the console understands; the controller checks its size and shape. Under HA a follower forwards the write to the leader.",
    params(("name" = String, Path, description = "The record's name, 1 to 64 characters without `/` or control characters.", example = "slow-backends")),
    request_body(content = serde_json::Value, content_type = "application/json", description = "The record."),
    responses(
        (status = 200, description = "Stored; the body is the record as the console reads it.", body = serde_json::Value),
        (status = 409, description = "The record changed since it was read (`code: stale`), the kind is full, or a cluster member runs an older build.", body = crate::openapi::ErrorBody),
        (status = 422, description = "The body is not valid JSON, or fails the checks for this kind.", body = crate::openapi::ErrorBody),
        (status = 503, description = "The cluster could not take the write.", body = crate::openapi::ErrorBody),
    )
)]
#[allow(dead_code)]
async fn filters_put() {}

#[utoipa::path(
    delete, path = "/ui/filters/{name}", tag = "Console records",
    summary = "Delete a saved filter",
    description = "Removes the record.",
    params(("name" = String, Path, description = "The record's name.", example = "slow-backends")),
    responses(
        (status = 204, description = "Deleted."),
        (status = 404, description = "No such record.", body = crate::openapi::ErrorBody),
        (status = 409, description = "A cluster member runs an older build.", body = crate::openapi::ErrorBody),
        (status = 503, description = "The cluster could not take the write.", body = crate::openapi::ErrorBody),
    )
)]
#[allow(dead_code)]
async fn filters_delete() {}

#[utoipa::path(
    get, path = "/ui/node-tags", tag = "Console records",
    summary = "List node tags",
    description = "Every node tags record the console has saved, as `{\"items\": [...]}`; each item carries its `name`.",
    responses((status = 200, description = "The records.", body = RecordList))
)]
#[allow(dead_code)]
async fn node_tags_list() {}

#[utoipa::path(
    get, path = "/ui/node-tags/{name}", tag = "Console records",
    summary = "Read one node tags record",
    description = "The record named `name`, with the `name` added to the body.",
    params(("name" = String, Path, description = "The record's name, 1 to 64 characters without `/` or control characters.", example = "edge-1")),
    responses(
        (status = 200, description = "The record.", body = serde_json::Value),
        (status = 404, description = "No such record.", body = crate::openapi::ErrorBody),
    )
)]
#[allow(dead_code)]
async fn node_tags_get() {}

#[utoipa::path(
    put, path = "/ui/node-tags/{name}", tag = "Console records",
    summary = "Create or replace a node tags record",
    description = "Stores the record under `name` (at most 1000 records of this kind, 4 KiB each). A node tags record is a JSON object of tags for one node. Under HA a follower forwards the write to the leader.",
    params(("name" = String, Path, description = "The record's name, 1 to 64 characters without `/` or control characters.", example = "edge-1")),
    request_body(content = serde_json::Value, content_type = "application/json", description = "The record."),
    responses(
        (status = 200, description = "Stored; the body is the record as the console reads it.", body = serde_json::Value),
        (status = 409, description = "The record changed since it was read (`code: stale`), the kind is full, or a cluster member runs an older build.", body = crate::openapi::ErrorBody),
        (status = 422, description = "The body is not valid JSON, or fails the checks for this kind.", body = crate::openapi::ErrorBody),
        (status = 503, description = "The cluster could not take the write.", body = crate::openapi::ErrorBody),
    )
)]
#[allow(dead_code)]
async fn node_tags_put() {}

#[utoipa::path(
    delete, path = "/ui/node-tags/{name}", tag = "Console records",
    summary = "Delete a node tags record",
    description = "Removes the record.",
    params(("name" = String, Path, description = "The record's name.", example = "edge-1")),
    responses(
        (status = 204, description = "Deleted."),
        (status = 404, description = "No such record.", body = crate::openapi::ErrorBody),
        (status = 409, description = "A cluster member runs an older build.", body = crate::openapi::ErrorBody),
        (status = 503, description = "The cluster could not take the write.", body = crate::openapi::ErrorBody),
    )
)]
#[allow(dead_code)]
async fn node_tags_delete() {}

#[utoipa::path(
    get, path = "/ui/layout", tag = "Console records",
    summary = "Read the form layout",
    description = "A single record, not a named one. The console's form layout: `version` (always 1) and `fields`, a map from a config path to `group`, `order`, `widget`, `advanced`, `page` and `help`; at most 64 KiB.",
    responses(
        (status = 200, description = "The record.", body = serde_json::Value),
        (status = 404, description = "None is stored.", body = crate::openapi::ErrorBody),
    )
)]
#[allow(dead_code)]
async fn layout_get() {}

#[utoipa::path(
    put, path = "/ui/layout", tag = "Console records",
    summary = "Replace the form layout",
    description = "The console's form layout: `version` (always 1) and `fields`, a map from a config path to `group`, `order`, `widget`, `advanced`, `page` and `help`; at most 64 KiB.",
    request_body(content = serde_json::Value, content_type = "application/json", description = "The record."),
    responses(
        (status = 200, description = "Stored.", body = serde_json::Value),
        (status = 409, description = "A cluster member runs an older build.", body = crate::openapi::ErrorBody),
        (status = 422, description = "The body is not valid JSON or fails the checks.", body = crate::openapi::ErrorBody),
        (status = 503, description = "The cluster could not take the write.", body = crate::openapi::ErrorBody),
    )
)]
#[allow(dead_code)]
async fn layout_put() {}

#[utoipa::path(
    delete, path = "/ui/layout", tag = "Console records",
    summary = "Delete the form layout",
    description = "Removes it.",
    responses(
        (status = 204, description = "Deleted."),
        (status = 404, description = "None is stored.", body = crate::openapi::ErrorBody),
        (status = 409, description = "A cluster member runs an older build.", body = crate::openapi::ErrorBody),
        (status = 503, description = "The cluster could not take the write.", body = crate::openapi::ErrorBody),
    )
)]
#[allow(dead_code)]
async fn layout_delete() {}

#[utoipa::path(
    get, path = "/ui/defaults", tag = "Console records",
    summary = "Read the defaults record",
    description = "A single record, not a named one. The console's defaults for new records, a JSON object of at most 1 KiB. With none stored the answer is `{}`.",
    responses(
        (status = 200, description = "The record.", body = serde_json::Value),

    )
)]
#[allow(dead_code)]
async fn defaults_get() {}

#[utoipa::path(
    put, path = "/ui/defaults", tag = "Console records",
    summary = "Replace the defaults record",
    description = "The console's defaults for new records, a JSON object of at most 1 KiB.",
    request_body(content = serde_json::Value, content_type = "application/json", description = "The record."),
    responses(
        (status = 200, description = "Stored.", body = serde_json::Value),
        (status = 409, description = "A cluster member runs an older build.", body = crate::openapi::ErrorBody),
        (status = 422, description = "The body is not valid JSON or fails the checks.", body = crate::openapi::ErrorBody),
        (status = 503, description = "The cluster could not take the write.", body = crate::openapi::ErrorBody),
    )
)]
#[allow(dead_code)]
async fn defaults_put() {}

#[utoipa::path(
    delete, path = "/ui/defaults", tag = "Console records",
    summary = "Delete the defaults record",
    description = "Removes it.",
    responses(
        (status = 204, description = "Deleted."),
        (status = 404, description = "None is stored.", body = crate::openapi::ErrorBody),
        (status = 409, description = "A cluster member runs an older build.", body = crate::openapi::ErrorBody),
        (status = 503, description = "The cluster could not take the write.", body = crate::openapi::ErrorBody),
    )
)]
#[allow(dead_code)]
async fn defaults_delete() {}

#[utoipa::path(
    get, path = "/ui/sessions/{name}", tag = "Console records",
    summary = "Read a console session",
    description = "A browser session of the console, named by the SHA-256 of its id in lowercase hex. Expired sessions read as absent. Used by `wayhouse-ui` with `--session-store controller`.",
    params(("name" = String, Path, description = "SHA-256 of the session id, 64 lowercase hex digits.")),
    responses(
        (status = 200, description = "The session: `role`, `username`, `subject`, `created`, `expires`, `last_seen` and opaque `data`.", body = Object),
        (status = 404, description = "No such live session.", body = crate::openapi::ErrorBody),
    )
)]
#[allow(dead_code)]
async fn sessions_get() {}

#[utoipa::path(
    put, path = "/ui/sessions/{name}", tag = "Console records",
    summary = "Start a console session",
    description = "Stores a session. `cap` (query, default 1000) is the most live sessions to hold: at the cap, expired ones go first, then the oldest of the lowest role; a session that every stored one outranks is refused with `409`.",
    params(
        ("name" = String, Path, description = "SHA-256 of the session id, 64 lowercase hex digits."),
        ("cap" = Option<u32>, Query, description = "Most live sessions to hold.")
    ),
    request_body = Object,
    responses(
        (status = 204, description = "Stored."),
        (status = 409, description = "The store is full of sessions of a higher role, or a cluster member runs an older build.", body = crate::openapi::ErrorBody),
        (status = 422, description = "A malformed body, name or `cap`.", body = crate::openapi::ErrorBody),
        (status = 503, description = "The cluster could not take the write.", body = crate::openapi::ErrorBody),
    )
)]
#[allow(dead_code)]
async fn sessions_put() {}

#[utoipa::path(
    delete, path = "/ui/sessions/{name}", tag = "Console records",
    summary = "End a console session",
    description = "Removes the session (sign-out or revoke).",
    params(("name" = String, Path, description = "SHA-256 of the session id.")),
    responses(
        (status = 204, description = "Removed."),
        (status = 404, description = "No such session.", body = crate::openapi::ErrorBody),
    )
)]
#[allow(dead_code)]
async fn sessions_delete() {}

#[utoipa::path(
    delete, path = "/ui/sessions", tag = "Console records",
    summary = "End every session of one person",
    description = "Removes every console session whose `username` is the given one. Under HA a follower forwards the request to the leader.",
    params(("username" = String, Query, description = "The audit name, for example `sso:ada`.")),
    responses(
        (status = 200, description = "`{\"ended\": 2}`: how many were removed.", body = Object),
        (status = 400, description = "No `username`."),
        (status = 422, description = "An empty `username`.", body = crate::openapi::ErrorBody),
        (status = 503, description = "The cluster could not take the write.", body = crate::openapi::ErrorBody),
    )
)]
#[allow(dead_code)]
async fn sessions_delete_user() {}

#[utoipa::path(
    post, path = "/ui/sessions/{name}/touch", tag = "Console records",
    summary = "Record activity on a console session",
    description = "Sets `last_seen` to now on a live session; never backwards, and an expired session is not revived (`404`).",
    params(("name" = String, Path, description = "SHA-256 of the session id.")),
    responses(
        (status = 204, description = "Recorded."),
        (status = 404, description = "No such live session.", body = crate::openapi::ErrorBody),
    )
)]
#[allow(dead_code)]
async fn sessions_touch() {}

#[utoipa::path(
    post, path = "/ui/dashboards/{name}/rename", tag = "Console records",
    summary = "Rename a dashboard",
    description = "Renames the dashboard. With `revision` the rename fails with `409` (`code: stale`) when the dashboard was saved since you read it.",
    params(("name" = String, Path, description = "The dashboard's current name.", example = "main")),
    request_body = RenameBody,
    responses(
        (status = 200, description = "Renamed.", body = RenameAnswer),
        (status = 404, description = "No such dashboard.", body = crate::openapi::ErrorBody),
        (status = 409, description = "Stale, the new name is taken, or a cluster member runs an older build.", body = crate::openapi::ErrorBody),
        (status = 422, description = "A malformed body or an invalid name.", body = crate::openapi::ErrorBody),
        (status = 503, description = "The cluster could not take the write.", body = crate::openapi::ErrorBody),
    )
)]
#[allow(dead_code)]
async fn dashboards_rename() {}

/// The body of `POST /ui/dashboards/{name}/rename`.
#[derive(utoipa::ToSchema)]
#[allow(dead_code)] // documentation type: the real type is local to `rename_dashboard`
struct RenameBody {
    /// The new name.
    #[schema(example = "ops")]
    to: String,
    /// The revision the caller read; the rename fails if the dashboard changed since.
    revision: Option<u64>,
}

/// The answer to a rename.
#[derive(utoipa::ToSchema)]
#[allow(dead_code)] // documentation type: the real body is built inline
struct RenameAnswer {
    /// The new name.
    #[schema(example = "ops")]
    name: String,
}

/// A list of console records.
#[derive(utoipa::ToSchema)]
#[allow(dead_code)] // documentation type: the real body is built inline in `list`
struct RecordList {
    /// The records, each with its `name`.
    #[schema(value_type = Vec<Object>)]
    items: Vec<serde_json::Value>,
}

#[utoipa::path(
    get, path = "/secrets", tag = "Cluster secrets",
    summary = "List cluster secrets",
    description = "What is stored, by name, with when it was set and under which key. Never a value and never the ciphertext. Secrets are the values a config refers to as `{ secret: name }`.",
    responses((status = 200, description = "The secrets.", body = SecretList))
)]
#[allow(dead_code)]
async fn secrets_list() {}

#[utoipa::path(
    put, path = "/secrets/{name}", tag = "Cluster secrets",
    summary = "Set a cluster secret",
    description = "Seals the value on this controller and replicates only the ciphertext; under HA the entry reaches the leader as ciphertext, so the request that carried the value is never forwarded. \
Needs `--secret-key-file`. A `rev` orders replacements so a stale write cannot win. At most 2048 secrets (tunnel keys are counted apart). The value is never logged.",
    params(("name" = String, Path, description = "1 to 63 characters of `a-z`, `0-9` and `-`, not starting or ending with `-`.", example = "db-password")),
    request_body = SecretValueBody,
    responses(
        (status = 200, description = "Stored.", body = SecretStored),
        (status = 400, description = "The body is not `{\"value\": \"...\"}`, the value's size is out of range, or the name is not valid.", body = crate::openapi::ErrorBody),
        (status = 409, description = "The controller has no secret key, the store is full, or a cluster member lacks the active key or runs an older build.", body = crate::openapi::ErrorBody),
        (status = 503, description = "The cluster could not take the write.", body = crate::openapi::ErrorBody),
    )
)]
#[allow(dead_code)]
async fn secrets_put() {}

#[utoipa::path(
    delete, path = "/secrets/{name}", tag = "Cluster secrets",
    summary = "Delete a cluster secret",
    description = "Removes the secret. Under HA the log is purged so the superseded ciphertext does not linger.",
    params(("name" = String, Path, description = "The secret's name.", example = "db-password")),
    responses(
        (status = 204, description = "Deleted."),
        (status = 404, description = "No such secret.", body = crate::openapi::ErrorBody),
        (status = 409, description = "A cluster member runs an older build.", body = crate::openapi::ErrorBody),
        (status = 503, description = "The cluster could not take the write.", body = crate::openapi::ErrorBody),
    )
)]
#[allow(dead_code)]
async fn secrets_delete() {}

#[utoipa::path(
    get, path = "/secrets/{name}/sealed", tag = "Cluster secrets",
    summary = "Read a secret's ciphertext",
    description = "The sealed form a proxy opens with its own copy of the key. The proxy token may call it; the console's token may not.",
    params(("name" = String, Path, description = "The secret's name.", example = "db-password")),
    responses(
        (status = 200, description = "The sealed value.", body = SealedAnswer),
        (status = 404, description = "No such secret.", body = crate::openapi::ErrorBody),
    )
)]
#[allow(dead_code)]
async fn secrets_sealed() {}

#[utoipa::path(
    post, path = "/secrets/rewrap", tag = "Cluster secrets",
    summary = "Re-encrypt every cluster secret under the active key",
    description = "Step 2 of a key rotation, next to `POST /admin/plugins/secrets/rewrap`. Refused while a cluster member lacks the active key. A secret replaced meanwhile is skipped and reported.",
    responses(
        (status = 200, description = "What was done.", body = ClusterRewrapAnswer),
        (status = 409, description = "The controller has no secret key, or a member lacks the active key or runs an older build.", body = crate::openapi::ErrorBody),
        (status = 503, description = "The cluster could not take the write.", body = crate::openapi::ErrorBody),
    )
)]
#[allow(dead_code)]
async fn secrets_rewrap() {}

/// The cluster secrets.
#[derive(utoipa::ToSchema)]
#[allow(dead_code)] // documentation type: the real body is built inline in `list_secrets`
struct SecretList {
    /// One entry per secret: `name`, `key_id`, `set_at` and, when set, `rev` and `actor`.
    #[schema(value_type = Vec<Object>, example = json!([{"name": "db-password", "key_id": "k1", "set_at": 1764144000}]))]
    items: Vec<serde_json::Value>,
}

/// The body of `PUT /secrets/{name}`.
#[derive(utoipa::ToSchema)]
#[allow(dead_code)] // documentation type: the real type is `SecretBody`
struct SecretValueBody {
    /// The secret's value.
    value: String,
}

/// The answer to setting a secret.
#[derive(utoipa::ToSchema)]
#[allow(dead_code)] // documentation type: the real body is built inline in `put_secret`
struct SecretStored {
    /// The secret's name.
    #[schema(example = "db-password")]
    name: String,
    /// Always `true`.
    set: bool,
    /// The key it is sealed under.
    key_id: String,
    /// When it was set, Unix seconds.
    set_at: u64,
}

/// A sealed secret.
#[derive(utoipa::ToSchema)]
#[allow(dead_code)] // documentation type: the real body is built inline in `read_sealed`
struct SealedAnswer {
    /// The key it is sealed under.
    key_id: String,
    /// The nonce, base64.
    nonce: String,
    /// The ciphertext, base64.
    ciphertext: String,
    /// The replacement counter, when set.
    rev: Option<u64>,
}

/// The answer to a cluster secret re-wrap.
#[derive(utoipa::ToSchema)]
#[allow(dead_code)] // documentation type: the real body is built inline in `rewrap_secrets`
struct ClusterRewrapAnswer {
    /// How many secrets were sealed again.
    rewrapped: u64,
    /// Names that changed while the re-wrap ran and were left alone.
    skipped: Vec<String>,
    /// Names this node could not open.
    unreadable: Vec<String>,
    /// The key id everything is sealed under now.
    active_key_id: String,
}

#[utoipa::path(
    get, path = "/features", tag = "Feature flags",
    summary = "The controller's feature flags",
    description = "`flags` are the controller's own flags with the overrides in force. `proxy_flags` are the proxy flags as the fleet sees them (default and override); the value from a proxy's config is the console's to overlay, and each node's build decides `available`.",
    responses((status = 200, description = "The flags.", body = FlagsAnswer))
)]
#[allow(dead_code)]
async fn features_get() {}

#[utoipa::path(
    get, path = "/features/overrides", tag = "Feature flags",
    summary = "List feature overrides",
    description = "The overrides an operator set, each with its value, reason, when it was set and when it expires. The proxy token may call it: proxies read it to apply overrides.",
    responses((status = 200, description = "The overrides.", body = RecordList))
)]
#[allow(dead_code)]
async fn overrides_list() {}

#[utoipa::path(
    put, path = "/features/overrides/{name}", tag = "Feature flags",
    summary = "Override a feature flag",
    description = "Sets a fleet-wide override of a flag. A flag whose override may only turn it off (`off_only`) cannot be switched on, and a flag that removes a protection needs an expiry (`expires_at` or `ttl_secs`, not both). \
At most 64 overrides. The controller stamps the time itself; the actor is the `X-Actor` header.",
    params(("name" = String, Path, description = "The flag's name, `a-z`, `0-9` and `_`.", example = "admin_write_backends")),
    request_body = OverrideBody,
    responses(
        (status = 200, description = "Stored.", body = serde_json::Value),
        (status = 409, description = "Too many overrides, or a cluster member runs an older build.", body = crate::openapi::ErrorBody),
        (status = 422, description = "A malformed body, both `expires_at` and `ttl_secs`, an expiry in the past, or a flag that may not be overridden this way.", body = crate::openapi::ErrorBody),
        (status = 503, description = "The cluster could not take the write.", body = crate::openapi::ErrorBody),
    )
)]
#[allow(dead_code)]
async fn overrides_put() {}

#[utoipa::path(
    delete, path = "/features/overrides/{name}", tag = "Feature flags",
    summary = "Remove a feature override",
    description = "The flag goes back to its configured or default value.",
    params(("name" = String, Path, description = "The flag's name.", example = "admin_write_backends")),
    responses(
        (status = 204, description = "Removed."),
        (status = 404, description = "No such override.", body = crate::openapi::ErrorBody),
        (status = 409, description = "A cluster member runs an older build.", body = crate::openapi::ErrorBody),
        (status = 503, description = "The cluster could not take the write.", body = crate::openapi::ErrorBody),
    )
)]
#[allow(dead_code)]
async fn overrides_delete() {}

/// The answer to `GET /features`.
#[derive(utoipa::ToSchema)]
#[allow(dead_code)] // documentation type: the real body is built inline in `flags`
struct FlagsAnswer {
    /// The controller's flags, each with its name, value, source, scope, whether it applies live, and what turning it off costs.
    #[schema(value_type = Vec<Object>)]
    flags: Vec<serde_json::Value>,
    /// The proxy flags as the fleet sees them.
    #[schema(value_type = Vec<Object>)]
    proxy_flags: Vec<serde_json::Value>,
}

/// The OpenAPI paths of the console records, cluster secrets and feature overrides.
#[derive(utoipa::OpenApi)]
#[openapi(
    paths(
        dashboards_list,
        dashboards_get,
        dashboards_put,
        dashboards_delete,
        themes_list,
        themes_get,
        themes_put,
        themes_delete,
        filters_list,
        filters_get,
        filters_put,
        filters_delete,
        node_tags_list,
        node_tags_get,
        node_tags_put,
        node_tags_delete,
        layout_get,
        layout_put,
        layout_delete,
        defaults_get,
        defaults_put,
        defaults_delete,
        dashboards_rename,
        sessions_get,
        sessions_put,
        sessions_delete,
        sessions_delete_user,
        sessions_touch,
        secrets_list,
        secrets_put,
        secrets_delete,
        secrets_sealed,
        secrets_rewrap,
        features_get,
        overrides_list,
        overrides_put,
        overrides_delete
    ),
    tags(
        (name = "Console records", description = "What the console saves in the cluster: dashboards, themes, saved filters, node tags, the form layout and defaults."),
        (name = "Cluster secrets", description = "Values a config refers to as `{ secret: name }`, sealed by the controller. The API never returns a value."),
        (name = "Feature flags", description = "The controller's flags and the fleet-wide overrides."),
    ),
)]
pub(crate) struct UiDataDoc;

#[cfg(test)]
mod tests {
    #[test]
    fn the_actor_header_is_cut_to_128_characters() {
        let mut h = HeaderMap::new();
        h.insert("x-actor", "a".repeat(500).parse().unwrap());
        assert_eq!(super::actor(&h).unwrap().len(), 128);
    }

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use serde_json::{json, Value};
    use tower::ServiceExt;

    use super::*;

    /// A key for the tests: 32 bytes, base64.
    const KEY: &str = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";

    fn app(token: Option<&str>) -> (Router, UiStore, tempfile::TempDir) {
        app_with(token, wayhouse_secrets::Keyring::parse(KEY).unwrap())
    }

    fn app_with(
        token: Option<&str>,
        keyring: wayhouse_secrets::Keyring,
    ) -> (Router, UiStore, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::kv::Db::open(dir.path()).unwrap();
        let store = UiStore::open(&db).unwrap();
        let state = UiState {
            store: store.clone(),
            auth_token: token.and_then(crate::fixed_token),
            ha: None,
            keyring: wayhouse_secrets::KeyringHandle::new(keyring),
        };
        (router(state), store, dir)
    }

    async fn call(
        app: &Router,
        method: &str,
        uri: &str,
        body: Value,
        token: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder().method(method).uri(uri);
        if let Some(t) = token {
            req = req.header("authorization", format!("Bearer {t}"));
        }
        let resp = app
            .clone()
            .oneshot(req.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn dash() -> Value {
        json!({"widgets": [{"id": "nodes", "width": 6}, {"id": "from-the-future", "width": 3}]})
    }

    fn flag<'a>(v: &'a Value, name: &str) -> &'a Value {
        v["flags"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["name"] == name)
            .unwrap()
    }

    fn hash(n: u32) -> String {
        format!("{n:064x}")
    }

    fn session(role: &str, ttl: i64) -> Value {
        let now = super::unix_now() as i64;
        json!({"role": role, "username": "sso:alice", "created": now,
               "expires": now + ttl, "last_seen": now})
    }

    #[test]
    fn only_a_stored_session_skips_the_upgrade_gate() {
        let (_app, store, _d) = app(None);
        let st = UiState {
            store: store.clone(),
            auth_token: None,
            ha: None,
            keyring: wayhouse_secrets::KeyringHandle::new(
                wayhouse_secrets::Keyring::parse(KEY).unwrap(),
            ),
        };
        let now = super::unix_now();
        store
            .apply_local(&UiOp::SessionCreate {
                name: hash(1),
                value: session("admin", 600),
                cap: 10,
                now,
            })
            .unwrap();
        let touch = |n: u32| UiOp::SessionTouch {
            name: hash(n),
            last_seen: now,
            now,
        };
        let del = |n: u32| UiOp::Delete {
            kind: Kind::UiSession,
            name: hash(n),
        };
        assert!(skips_upgrade_gate(&st, &touch(1)) && skips_upgrade_gate(&st, &del(1)));
        assert!(!skips_upgrade_gate(&st, &touch(2)), "unknown name");
        assert!(!skips_upgrade_gate(&st, &del(2)), "unknown name");
        let other = UiOp::Delete {
            kind: Kind::Dashboard,
            name: hash(1),
        };
        assert!(!skips_upgrade_gate(&st, &other));
    }

    #[tokio::test]
    async fn a_session_is_created_read_touched_and_deleted() {
        let (app, _s, _d) = app(Some("t"));
        let path = format!("/ui/sessions/{}", hash(1));
        let (st, _) = call(&app, "PUT", &path, session("admin", 600), Some("t")).await;
        assert_eq!(st, StatusCode::NO_CONTENT);
        let (st, v) = call(&app, "GET", &path, Value::Null, Some("t")).await;
        assert_eq!((st, v["role"].clone()), (StatusCode::OK, json!("admin")));
        let (st, _) = call(
            &app,
            "POST",
            &format!("{path}/touch"),
            Value::Null,
            Some("t"),
        )
        .await;
        assert_eq!(st, StatusCode::NO_CONTENT);
        let (st, _) = call(&app, "DELETE", &path, Value::Null, Some("t")).await;
        assert_eq!(st, StatusCode::NO_CONTENT);
        let (st, _) = call(&app, "GET", &path, Value::Null, Some("t")).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        let (st, _) = call(
            &app,
            "POST",
            &format!("{path}/touch"),
            Value::Null,
            Some("t"),
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn every_session_of_one_person_can_be_ended() {
        let (app, _s, _d) = app(Some("t"));
        for (n, who) in [(1, "sso:alice"), (2, "sso:bob"), (3, "sso:alice")] {
            let mut v = session("admin", 600);
            v["username"] = json!(who);
            let path = format!("/ui/sessions/{}", hash(n));
            call(&app, "PUT", &path, v, Some("t")).await;
        }
        let path = "/ui/sessions?username=sso%3Aalice";
        let (st, v) = call(&app, "DELETE", path, Value::Null, Some("t")).await;
        assert_eq!((st, v), (StatusCode::OK, json!({"ended": 2})));
        for (n, want) in [(1, 404), (2, 200), (3, 404)] {
            let path = format!("/ui/sessions/{}", hash(n));
            let (st, _) = call(&app, "GET", &path, Value::Null, Some("t")).await;
            assert_eq!(st.as_u16(), want, "session {n}");
        }
        let (st, _) = call(&app, "DELETE", path, Value::Null, None).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn an_expired_session_reads_as_absent_and_a_bad_one_is_refused() {
        let (app, _s, _d) = app(Some("t"));
        let path = format!("/ui/sessions/{}", hash(2));
        call(&app, "PUT", &path, session("viewer", 600), Some("t")).await;
        // Same name again, already expired: the stored one is replaced and now reads as absent.
        call(&app, "PUT", &path, session("viewer", -5), Some("t")).await;
        let (st, _) = call(&app, "GET", &path, Value::Null, Some("t")).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        let (st, _) = call(
            &app,
            "PUT",
            "/ui/sessions/not-a-hash",
            session("viewer", 60),
            Some("t"),
        )
        .await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
        let (st, _) = call(
            &app,
            "PUT",
            &format!("/ui/sessions/{}?cap=0", hash(3)),
            session("viewer", 60),
            Some("t"),
        )
        .await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn the_cap_in_the_query_keeps_a_lower_role_from_evicting_an_admin() {
        let (app, _s, _d) = app(Some("t"));
        let put = |n: u32, role: &'static str| {
            let app = app.clone();
            async move {
                call(
                    &app,
                    "PUT",
                    &format!("/ui/sessions/{}?cap=1", hash(n)),
                    session(role, 600),
                    Some("t"),
                )
                .await
                .0
            }
        };
        assert_eq!(put(1, "admin").await, StatusCode::NO_CONTENT);
        assert_eq!(put(2, "viewer").await, StatusCode::CONFLICT);
        assert_eq!(
            put(3, "admin").await,
            StatusCode::NO_CONTENT,
            "an equal role takes the place"
        );
    }

    #[tokio::test]
    async fn sessions_need_the_bearer_token() {
        let (app, _s, _d) = app(Some("t"));
        let path = format!("/ui/sessions/{}", hash(1));
        let (st, _) = call(&app, "PUT", &path, session("admin", 600), None).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn an_override_turns_a_flag_off_until_it_is_deleted() {
        let (app, _s, _d) = app(None);
        let (_, v) = call(&app, "GET", "/features", Value::Null, None).await;
        assert_eq!(flag(&v, "plugin_webhooks")["source"], "default");
        let body = json!({"value": false, "reason": "webhook storm"});
        let (st, got) = call(
            &app,
            "PUT",
            "/features/overrides/plugin_webhooks",
            body,
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{got}");
        assert_eq!(got["reason"], "webhook storm");
        let (_, v) = call(&app, "GET", "/features", Value::Null, None).await;
        assert_eq!(flag(&v, "plugin_webhooks")["value"], false);
        assert_eq!(flag(&v, "plugin_webhooks")["source"], "override");
        let (_, list) = call(&app, "GET", "/features/overrides", Value::Null, None).await;
        assert_eq!(list["items"][0]["name"], "plugin_webhooks");
        let (st, _) = call(
            &app,
            "DELETE",
            "/features/overrides/plugin_webhooks",
            Value::Null,
            None,
        )
        .await;
        assert_eq!(st, StatusCode::NO_CONTENT);
        let (_, v) = call(&app, "GET", "/features", Value::Null, None).await;
        assert_eq!(flag(&v, "plugin_webhooks")["value"], true);
    }

    #[tokio::test]
    async fn the_proxy_flags_are_listed_with_the_overrides_that_apply_to_them() {
        let (app, _s, _d) = app(None);
        let (_, v) = call(&app, "GET", "/features", Value::Null, None).await;
        let proxy = |v: &Value, n: &str| {
            v["proxy_flags"]
                .as_array()
                .unwrap()
                .iter()
                .find(|f| f["name"] == n)
                .unwrap()
                .clone()
        };
        assert_eq!(proxy(&v, "geo")["scope"], "proxy");
        assert_eq!(proxy(&v, "geo")["source"], "default");
        let body = json!({"value": false, "reason": "geo db wrong", "expires_at": now() + 600});
        let (st, got) = call(&app, "PUT", "/features/overrides/geo", body, None).await;
        assert_eq!(st, StatusCode::OK, "{got}");
        let (_, v) = call(&app, "GET", "/features", Value::Null, None).await;
        assert_eq!(proxy(&v, "geo")["value"], false);
        assert_eq!(proxy(&v, "geo")["source"], "override");
    }

    #[tokio::test]
    async fn operator_tags_are_stored_per_node_and_listed() {
        let (app, _s, _d) = app(None);
        let tags = json!({"tags": {"env": "prod"}});
        let (st, got) = call(&app, "PUT", "/ui/node-tags/fra-1", tags.clone(), None).await;
        assert_eq!(
            (st, &got["name"]),
            (StatusCode::OK, &json!("fra-1")),
            "{got}"
        );
        let (st, _) = call(
            &app,
            "PUT",
            "/ui/node-tags/x",
            json!({"tags": {"Env": "p"}}),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
        let (_, list) = call(&app, "GET", "/ui/node-tags", Value::Null, None).await;
        assert_eq!(
            list["items"],
            json!([{"name": "fra-1", "tags": {"env": "prod"}}])
        );
        let (st, _) = call(&app, "DELETE", "/ui/node-tags/fra-1", Value::Null, None).await;
        assert_eq!(st, StatusCode::NO_CONTENT);
        let (st, _) = call(&app, "DELETE", "/ui/node-tags/fra-1", Value::Null, None).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn an_override_the_registry_forbids_is_refused() {
        let (app, _s, _d) = app(None);
        let put = |n: &str, b: Value| {
            let app = app.clone();
            let uri = format!("/features/overrides/{n}");
            async move { call(&app, "PUT", &uri, b, None).await }
        };
        let (st, _) = put("plugin_webhooks", json!({"value": true, "reason": "r"})).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "off_only refuses on");
        let (st, _) = put("nope", json!({"value": false, "reason": "r"})).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "unknown flag");
        let (st, _) = put("plugin_webhooks", json!({"value": false})).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "a reason is required");
        let (st, _) = put("rate_limit", json!({"value": false, "reason": "r"})).await;
        assert_eq!(
            st,
            StatusCode::UNPROCESSABLE_ENTITY,
            "protection needs an expiry"
        );
        let (st, _) = put(
            "rate_limit",
            json!({"value": false, "reason": "r", "expires_at": 1}),
        )
        .await;
        assert_eq!(
            st,
            StatusCode::UNPROCESSABLE_ENTITY,
            "an expiry in the past"
        );
        let soon = now() + 600;
        let (st, _) = put(
            "rate_limit",
            json!({"value": false, "reason": "r", "expires_at": soon}),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
    }

    #[tokio::test]
    async fn a_ttl_is_turned_into_an_expiry_by_the_controller_and_a_protection_flag_is_capped() {
        let (app, _s, _d) = app(None);
        let put = |b: Value| {
            let app = app.clone();
            async move { call(&app, "PUT", "/features/overrides/rate_limit", b, None).await }
        };
        let before = now();
        let (st, got) = put(json!({"value": false, "reason": "r", "ttl_secs": 600})).await;
        assert_eq!(st, StatusCode::OK, "{got}");
        let exp = got["expires_at"].as_u64().unwrap();
        assert!((before + 600..=now() + 600).contains(&exp), "{exp}");
        let both =
            json!({"value": false, "reason": "r", "ttl_secs": 60, "expires_at": before + 60});
        assert_eq!(put(both).await.0, StatusCode::UNPROCESSABLE_ENTITY);
        let zero = json!({"value": false, "reason": "r", "ttl_secs": 0});
        assert_eq!(put(zero).await.0, StatusCode::UNPROCESSABLE_ENTITY);
        let long = json!({"value": false, "reason": "r", "ttl_secs": 8 * 24 * 3600});
        let (st, got) = put(long).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{got}");
        let forever = json!({"value": false, "reason": "r", "expires_at": u64::MAX});
        assert_eq!(put(forever).await.0, StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[derive(Clone, Default)]
    struct Log(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Log {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Log {
        type Writer = Log;
        fn make_writer(&'a self) -> Log {
            self.clone()
        }
    }

    #[tokio::test]
    async fn setting_and_deleting_an_override_leave_an_audit_line() {
        let log = Log::default();
        let _g = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(log.clone())
                .with_ansi(false)
                .finish(),
        );
        let (app, _s, _d) = app(None);
        let uri = "/features/overrides/plugin_webhooks";
        call(
            &app,
            "PUT",
            uri,
            json!({"value": false, "reason": "storm"}),
            None,
        )
        .await;
        call(&app, "DELETE", uri, Value::Null, None).await;
        let out = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        assert!(
            out.contains("feature override set") && out.contains("storm"),
            "{out}"
        );
        assert!(out.contains("feature override deleted"), "{out}");
    }

    #[tokio::test]
    async fn an_expired_override_no_longer_applies_and_features_need_the_token() {
        let (app, store, _d) = app(Some("t"));
        let rec = json!({"value": false, "reason": "r", "set_at": 1, "expires_at": 2});
        store
            .apply_local(&UiOp::Put {
                kind: Kind::FeatureOverride,
                name: "plugin_webhooks".into(),
                value: rec,
            })
            .unwrap();
        let (st, _) = call(&app, "GET", "/features", Value::Null, None).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
        let (_, v) = call(&app, "GET", "/features", Value::Null, Some("t")).await;
        assert_eq!(flag(&v, "plugin_webhooks")["value"], true);
    }

    #[tokio::test]
    async fn a_dashboard_is_saved_listed_exported_and_deleted() {
        let (app, _s, _d) = app(None);
        let (st, _) = call(&app, "PUT", "/ui/dashboards/ops", dash(), None).await;
        assert_eq!(st, StatusCode::OK);
        let (st, got) = call(&app, "GET", "/ui/dashboards/ops", Value::Null, None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(got["name"], "ops", "the export shape carries the name");
        assert_eq!(got["widgets"], dash()["widgets"]);
        let (_, list) = call(&app, "GET", "/ui/dashboards", Value::Null, None).await;
        assert_eq!(list["items"].as_array().unwrap().len(), 1);
        assert_eq!(list["items"][0]["name"], "ops");
        let (st, _) = call(&app, "DELETE", "/ui/dashboards/ops", Value::Null, None).await;
        assert_eq!(st, StatusCode::NO_CONTENT);
        let (st, _) = call(&app, "GET", "/ui/dashboards/ops", Value::Null, None).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_stale_dashboard_save_is_a_409_and_a_rename_moves_it_atomically() {
        let (app, _s, _d) = app(None);
        let (_, first) = call(&app, "PUT", "/ui/dashboards/ops", dash(), None).await;
        assert!(
            first.get("revision").is_none(),
            "an import is not told a revision"
        );
        let (_, first) = call(&app, "GET", "/ui/dashboards/ops", Value::Null, None).await;
        assert_eq!(first["revision"], 1);
        let mut mine = first.clone();
        mine["widgets"] = json!([{"id": "nodes", "width": 12}]);
        assert_eq!(
            call(&app, "PUT", "/ui/dashboards/ops", mine.clone(), None)
                .await
                .0,
            StatusCode::OK
        );
        // The same edit again, from the revision already replaced.
        let (st, body) = call(&app, "PUT", "/ui/dashboards/ops", mine, None).await;
        assert_eq!(
            (st, body["code"].as_str()),
            (StatusCode::CONFLICT, Some("stale"))
        );
        let (st, body) = call(
            &app,
            "POST",
            "/ui/dashboards/ops/rename",
            json!({"to": "noc", "revision": 1}),
            None,
        )
        .await;
        assert_eq!(
            (st, body["code"].as_str()),
            (StatusCode::CONFLICT, Some("stale"))
        );
        let (st, body) = call(
            &app,
            "POST",
            "/ui/dashboards/ops/rename",
            json!({"to": "noc", "revision": 2}),
            None,
        )
        .await;
        assert_eq!((st, body["name"].as_str()), (StatusCode::OK, Some("noc")));
        let (st, got) = call(&app, "GET", "/ui/dashboards/noc", Value::Null, None).await;
        assert_eq!((st, got["revision"].clone()), (StatusCode::OK, json!(3)));
        assert_eq!(
            call(&app, "GET", "/ui/dashboards/ops", Value::Null, None)
                .await
                .0,
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn the_path_name_wins_over_a_name_in_the_body() {
        let (app, store, _d) = app(None);
        let mut body = dash();
        body["name"] = json!("something else");
        call(&app, "PUT", "/ui/dashboards/ops", body, None).await;
        let stored = store
            .get(super::super::Kind::Dashboard, "ops")
            .unwrap()
            .unwrap();
        assert_eq!(stored["name"], "ops");
    }

    #[tokio::test]
    async fn a_malformed_or_oversize_import_is_a_422_naming_the_problem() {
        let (app, _s, _d) = app(None);
        let bad = json!({"widgets": [{"id": "nodes", "width": 99}]});
        let (st, body) = call(&app, "PUT", "/ui/dashboards/ops", bad, None).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            body["error"].as_str().unwrap().contains("widgets[0].width"),
            "{body}"
        );
        let (st, _) = call(&app, "PUT", "/ui/dashboards/ops", json!([1, 2]), None).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn a_saved_filter_of_the_wrong_shape_is_a_422_and_a_good_one_is_stored() {
        let (app, store, _d) = app(None);
        let (st, body) = call(
            &app,
            "PUT",
            "/ui/filters/gpus",
            json!({"q": "fra", "tags": ["gpu"]}),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{body}");
        for bad in [
            json!({"x": 1}),
            json!({"state": "broken"}),
            json!({"tags": ["=a"]}),
        ] {
            let (st, body) = call(&app, "PUT", "/ui/filters/bad", bad, None).await;
            assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        }
        assert!(store.get(Kind::SavedFilter, "bad").unwrap().is_none());
        assert!(store.get(Kind::SavedFilter, "gpus").unwrap().is_some());
    }

    #[tokio::test]
    async fn a_theme_that_fails_the_contrast_checks_is_a_422_naming_the_pair() {
        let (app, store, _d) = app(None);
        let pale = json!({"base": "light", "tokens": {"ink": "#bbbbbb"}});
        let (st, body) = call(&app, "PUT", "/ui/themes/pale", pale, None).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(
            body["error"].as_str().unwrap().contains("ink on bg is"),
            "{body}"
        );
        let failed: Vec<_> = body["failures"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["check"].as_u64().unwrap())
            .collect();
        assert_eq!(failed, [1, 1, 1, 4]);
        assert_eq!(body["failures"][0]["pair"], json!(["ink", "bg"]));
        assert!(store
            .get(super::super::Kind::Theme, "pale")
            .unwrap()
            .is_none());
        // A theme that passes is saved.
        let night = json!({"base": "dark", "tokens": {"bg": "#101216", "select": "#7fb0ff"}});
        let (st, body) = call(&app, "PUT", "/ui/themes/night", night, None).await;
        assert_eq!(st, StatusCode::OK, "{body}");
    }

    #[tokio::test]
    async fn a_full_collection_is_a_409() {
        let (app, _s, _d) = app(None);
        for i in 0..50 {
            let t = json!({"base": "dark", "tokens": {}});
            let (st, _) = call(&app, "PUT", &format!("/ui/themes/t{i}"), t, None).await;
            assert_eq!(st, StatusCode::OK);
        }
        let (st, _) = call(
            &app,
            "PUT",
            "/ui/themes/extra",
            json!({"base": "dark", "tokens": {}}),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn the_layout_override_and_the_defaults_are_single_records() {
        let (app, _s, _d) = app(None);
        let (st, _) = call(&app, "GET", "/ui/layout", Value::Null, None).await;
        assert_eq!(
            st,
            StatusCode::NOT_FOUND,
            "no record means use the shipped default"
        );
        let layout = json!({"version": 1, "fields": {"/settings/group": {"order": 1}}});
        assert_eq!(
            call(&app, "PUT", "/ui/layout", layout.clone(), None)
                .await
                .0,
            StatusCode::OK
        );
        assert_eq!(
            call(&app, "GET", "/ui/layout", Value::Null, None).await.1,
            layout
        );
        assert_eq!(
            call(&app, "DELETE", "/ui/layout", Value::Null, None)
                .await
                .0,
            StatusCode::NO_CONTENT
        );

        let (_, d) = call(&app, "GET", "/ui/defaults", Value::Null, None).await;
        assert_eq!(d, json!({}), "no defaults set reads as an empty object");
        let (st, body) = call(
            &app,
            "PUT",
            "/ui/defaults",
            json!({"dashboard": "ghost"}),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }

    #[tokio::test]
    async fn every_route_needs_the_bearer_token_when_one_is_set() {
        let (app, _s, _d) = app(Some("secret"));
        assert_eq!(
            call(&app, "GET", "/ui/dashboards", Value::Null, None)
                .await
                .0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            call(&app, "PUT", "/ui/layout", json!({}), Some("wrong"))
                .await
                .0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            call(&app, "GET", "/ui/dashboards", Value::Null, Some("secret"))
                .await
                .0,
            StatusCode::OK
        );
    }

    const VALUE: &str = "correct-horse-battery-staple";

    #[tokio::test]
    async fn a_cluster_secret_is_stored_as_ciphertext_and_listed_by_name_only() {
        let (app, store, _d) = app(None);
        let (st, got) = call(
            &app,
            "PUT",
            "/secrets/gossip-psk",
            json!({"value": VALUE}),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{got}");
        assert_eq!(got["name"], "gossip-psk");
        assert!(!got.to_string().contains(VALUE));
        let (_, list) = call(&app, "GET", "/secrets", Value::Null, None).await;
        assert_eq!(list["items"][0]["name"], "gossip-psk");
        assert!(
            list["items"][0].get("ciphertext").is_none() && list["items"][0].get("nonce").is_none()
        );
        assert!(!list.to_string().contains(VALUE));
        // Nothing the store keeps holds the plaintext.
        let stored = store
            .get(Kind::ClusterSecret, "gossip-psk")
            .unwrap()
            .unwrap()
            .to_string();
        assert!(!stored.contains(VALUE), "{stored}");
    }

    #[tokio::test]
    async fn rotation_rewraps_cluster_secrets_so_the_old_key_can_be_retired() {
        const KEY2: &str = "AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=";
        let (app, store, _d) = app(None);
        let put = json!({"value": VALUE});
        call(&app, "PUT", "/secrets/gossip-psk", put, None).await;
        // Step 1: the new key is appended to the file.
        let both = wayhouse_secrets::Keyring::parse(&format!("{KEY}\n{KEY2}")).unwrap();
        let rotated = router(UiState {
            store: store.clone(),
            auth_token: None,
            ha: None,
            keyring: wayhouse_secrets::KeyringHandle::new(both),
        });
        // Step 2: rewrap.
        let (st, r) = call(&rotated, "POST", "/secrets/rewrap", Value::Null, None).await;
        assert_eq!(st, StatusCode::OK, "{r}");
        assert_eq!(r["rewrapped"], 1, "{r}");
        let (_, list) = call(&rotated, "GET", "/secrets", Value::Null, None).await;
        assert_eq!(list["items"][0]["key_id"], r["active_key_id"]);
        assert!(list["items"][0]["set_at"].as_u64().is_some());
        let (_, again) = call(&rotated, "POST", "/secrets/rewrap", Value::Null, None).await;
        assert_eq!(again["rewrapped"], 0, "{again}");
        // Step 3: a proxy holding only the new key still opens it.
        let (_, sealed) = call(
            &rotated,
            "GET",
            "/secrets/gossip-psk/sealed",
            Value::Null,
            None,
        )
        .await;
        let sealed: wayhouse_secrets::Sealed = serde_json::from_value(sealed).unwrap();
        let new_only = wayhouse_secrets::Keyring::parse(KEY2).unwrap();
        assert_eq!(
            new_only
                .open_cluster("gossip-psk", &sealed)
                .unwrap()
                .expose(),
            VALUE.as_bytes()
        );
    }

    #[tokio::test]
    async fn rewrap_needs_a_key_and_the_controller_token() {
        let (app, _s, _d) = app_with(Some("t"), wayhouse_secrets::Keyring::default());
        let (st, _) = call(&app, "POST", "/secrets/rewrap", Value::Null, None).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
        let (st, _) = call(&app, "POST", "/secrets/rewrap", Value::Null, Some("t")).await;
        assert_eq!(st, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn the_sealed_form_opens_with_the_key_and_only_under_its_own_name() {
        let (app, _s, _d) = app(None);
        call(
            &app,
            "PUT",
            "/secrets/gossip-psk",
            json!({"value": VALUE}),
            None,
        )
        .await;
        let (st, sealed) = call(&app, "GET", "/secrets/gossip-psk/sealed", Value::Null, None).await;
        assert_eq!(st, StatusCode::OK, "{sealed}");
        let sealed: wayhouse_secrets::Sealed = serde_json::from_value(sealed).unwrap();
        let ring = wayhouse_secrets::Keyring::parse(KEY).unwrap();
        assert_eq!(
            ring.open_cluster("gossip-psk", &sealed).unwrap().expose(),
            VALUE.as_bytes()
        );
        assert!(ring.open_cluster("admin-token", &sealed).is_err());
        let (st, _) = call(&app, "GET", "/secrets/nope/sealed", Value::Null, None).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn every_put_moves_the_revision_forward_and_rewrap_upgrades_a_legacy_entry() {
        let (app, store, _d) = app(None);
        let rev = |v: &Value| v["rev"].as_u64().unwrap();
        let sealed = |app: &Router| {
            let app = app.clone();
            async move {
                call(&app, "GET", "/secrets/psk/sealed", Value::Null, None)
                    .await
                    .1
            }
        };
        call(&app, "PUT", "/secrets/psk", json!({"value": VALUE}), None).await;
        let first = sealed(&app).await;
        call(&app, "PUT", "/secrets/psk", json!({"value": VALUE}), None).await;
        let second = sealed(&app).await;
        assert!(rev(&second) > rev(&first), "{first} {second}");
        // The revision is bound into the tag: relabelled, it no longer opens.
        let ring = wayhouse_secrets::Keyring::parse(KEY).unwrap();
        let mut forged: wayhouse_secrets::Sealed = serde_json::from_value(second.clone()).unwrap();
        assert!(ring.open_cluster("psk", &forged).is_ok());
        forged.rev = Some(rev(&second) + 1);
        assert!(ring.open_cluster("psk", &forged).is_err());

        // An entry from before revisions: rewrap seals it again, as a revision, under the same key.
        let old = ring.seal_cluster("legacy", VALUE.as_bytes()).unwrap();
        let record = json!({
            "key_id": old.key_id, "nonce": old.nonce, "ciphertext": old.ciphertext, "set_at": 1
        });
        store
            .apply_local(&UiOp::Put {
                kind: Kind::ClusterSecret,
                name: "legacy".into(),
                value: record,
            })
            .unwrap();
        let (_, r) = call(&app, "POST", "/secrets/rewrap", Value::Null, None).await;
        assert_eq!(r["rewrapped"], 1, "{r}");
        let (_, now) = call(&app, "GET", "/secrets/legacy/sealed", Value::Null, None).await;
        let now: wayhouse_secrets::Sealed = serde_json::from_value(now).unwrap();
        assert!(now.rev.is_some());
        assert_eq!(
            ring.open_cluster("legacy", &now).unwrap().expose(),
            VALUE.as_bytes()
        );
    }

    #[tokio::test]
    async fn a_stale_apply_answers_a_retryable_409_and_a_resend_succeeds() {
        // The answer for a PUT that applied as stale (sealed against a revision that is no longer
        // the newest). The race itself is not run here: the state machine's side is
        // `a_secret_only_moves_to_a_higher_revision`.
        let r = answer(&Applied::Stale, || StatusCode::OK.into_response());
        assert_eq!(r.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(r.into_body(), 4096).await.unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["code"], "stale");
        assert!(v["error"].as_str().unwrap().contains("try again"), "{v}");

        // Two PUTs one after the other both succeed: each reads the revision the last one left.
        let (app, _store, _d) = app(None);
        let put = || call(&app, "PUT", "/secrets/psk", json!({"value": VALUE}), None);
        assert_eq!(put().await.0, StatusCode::OK);
        assert_eq!(put().await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn a_secret_can_be_replaced_and_deleted() {
        let (app, _s, _d) = app(None);
        call(
            &app,
            "PUT",
            "/secrets/admin-token",
            json!({"value": VALUE}),
            None,
        )
        .await;
        let (st, _) = call(
            &app,
            "PUT",
            "/secrets/admin-token",
            json!({"value": "another-long-value"}),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let (_, list) = call(&app, "GET", "/secrets", Value::Null, None).await;
        assert_eq!(list["items"].as_array().unwrap().len(), 1);
        let (st, _) = call(&app, "DELETE", "/secrets/admin-token", Value::Null, None).await;
        assert_eq!(st, StatusCode::NO_CONTENT);
        let (_, list) = call(&app, "GET", "/secrets", Value::Null, None).await;
        assert!(list["items"].as_array().unwrap().is_empty());
        let (st, _) = call(&app, "DELETE", "/secrets/admin-token", Value::Null, None).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn bad_requests_are_refused_without_echoing_the_value() {
        let (app, _s, _d) = app(None);
        let (st, _) = call(
            &app,
            "PUT",
            "/secrets/Bad_Name",
            json!({"value": VALUE}),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        let (st, got) = call(
            &app,
            "PUT",
            "/secrets/short",
            json!({"value": "tiny"}),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert!(got.to_string().contains("to 4096 bytes"));
        let (st, got) = call(
            &app,
            "PUT",
            "/secrets/x1",
            json!({"value": VALUE, "extra": 1}),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert!(!got.to_string().contains(VALUE), "{got}");
    }

    #[tokio::test]
    async fn without_a_key_a_secret_cannot_be_stored() {
        let (app, store, _d) = app_with(None, wayhouse_secrets::Keyring::default());
        let (st, got) = call(
            &app,
            "PUT",
            "/secrets/gossip-psk",
            json!({"value": VALUE}),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT, "{got}");
        assert!(store.list(Kind::ClusterSecret).unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_secret_routes_need_the_controller_token() {
        let (app, _s, _d) = app(Some("tok-tok-tok-tok"));
        for (m, uri) in [
            ("GET", "/secrets"),
            ("PUT", "/secrets/a1"),
            ("GET", "/secrets/a1/sealed"),
            ("DELETE", "/secrets/a1"),
        ] {
            let (st, _) = call(&app, m, uri, json!({"value": VALUE}), None).await;
            assert_eq!(st, StatusCode::UNAUTHORIZED, "{m} {uri}");
        }
    }

    #[test]
    fn the_store_refuses_a_cluster_secret_record_of_the_wrong_shape() {
        let bad =
            json!({"key_id": "k", "nonce": "n", "ciphertext": "c", "set_at": 1, "plaintext": "x"});
        assert!(crate::ui_data::validate(Kind::ClusterSecret, "ok-name", &bad).is_err());
        let good = json!({"key_id": "k", "nonce": "n", "ciphertext": "c", "set_at": 1});
        assert!(crate::ui_data::validate(Kind::ClusterSecret, "ok-name", &good).is_ok());
        assert!(crate::ui_data::validate(Kind::ClusterSecret, "Not Ok", &good).is_err());
    }
}
