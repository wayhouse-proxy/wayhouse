//! `POST /admin/adopt` (phase 12 slice 5, `docs/10` "Adoption") — the
//! operator-triggered, one-time role flip that turns a running `standalone`
//! tier into a `slave` of a newly-introduced parent, without a restart.
//!
//! `docs/10` names two correctness details to solve "when this is built,
//! not now" — this slice solves both the same, simple way:
//!
//! - *"The child's own revision history must not outrank the parent's once
//!   adopted."* Solved by **requiring the child to have no revision history
//!   of its own at all**: adoption is refused (`409`) unless both the config
//!   and intent stores are still empty. There is nothing subtler to get
//!   right about "whose history wins" if the child never had one — a
//!   `standalone` tier that has already accepted real writes must be
//!   decommissioned and replaced by a fresh one to join a hierarchy, not
//!   reconciled in place. A future slice could relax this (e.g. by replaying
//!   the child's own history as the *first* revisions accepted from the new
//!   parent), but that's a real design question, not a default to fall into.
//! - *"Adoption should require the child to be quiescent... so a write
//!   doesn't get reordered across the transition."* The same empty-store
//!   requirement gives this for free: an empty store has nothing in flight
//!   to reorder.
//!
//! On success: seeds from the new parent's current config (mirrors
//! `main.rs`'s own slave-startup seed step), flips the shared [`RoleHandle`]
//! to [`Role::Slave`] — instantly visible to `crate::api`'s and
//! `crate::intent::api`'s write gates, since they hold clones of the same
//! handle — then spawns the same `parent_client::run` +
//! `intent::relay::run` tasks `main.rs` would have spawned had `--role
//! slave` been passed at startup. From the outside, a freshly-adopted tier
//! is indistinguishable from one that booted as a slave to begin with.

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::api::AppState;
use crate::intent::api::IntentState;
use crate::role::{Role, RoleHandle};

#[derive(Clone)]
pub struct AdoptState {
    pub role: RoleHandle,
    pub config: Arc<AppState>,
    pub intent: Arc<IntentState>,
    /// Same posture as every other `/…*` surface in this crate: `None`
    /// leaves it open, a token gates it. Reuses the controller's own
    /// `--auth-token` rather than inventing a fourth secret.
    pub auth_token: crate::Token,
}

/// The OpenAPI path of the adoption route.
#[derive(utoipa::OpenApi)]
#[openapi(paths(adopt))]
pub(crate) struct AdoptDoc;

pub fn router(state: AdoptState) -> Router {
    Router::new()
        .route("/admin/adopt", post(adopt))
        .route_layer(axum::middleware::from_fn_with_state(
            wayhouse_http::server::BearerAuth::maybe_rotating(state.auth_token.clone()),
            wayhouse_http::server::require_bearer,
        ))
        .with_state(state)
}

/// The body of `POST /admin/adopt`.
#[derive(Deserialize, utoipa::ToSchema)]
struct AdoptRequest {
    /// The parent controller's base URL.
    #[schema(example = "https://root-ctl.example.com:9901")]
    parent_url: String,
    /// The bearer token this tier presents to the parent.
    #[serde(default)]
    parent_token: Option<String>,
}

/// What `POST /admin/adopt` answers.
#[derive(Serialize, utoipa::ToSchema)]
struct AdoptResponse {
    /// The parent's config revision this tier seeded from, if the parent
    /// already had one (mirrors `main.rs`'s own startup seed — `None` just
    /// means the parent's config log was empty at adoption time, not an
    /// error; the subscribe tail picks up whatever comes later).
    seeded_config_revision: Option<u64>,
}

#[derive(Serialize)]
struct ErrorResponse {
    error: String,
}

#[utoipa::path(
    post, path = "/admin/adopt", tag = "HA cluster",
    summary = "Make this controller a slave of a parent",
    description = "Turns an empty standalone controller into a `slave` tier that relays a parent controller's config and \
intent streams. It seeds from the parent's current config, then keeps following it; from then on it refuses direct \
config writes (`403`). It only works on a controller with no revision history, and not on an HA controller (start \
that tier with `--role slave` instead). There is no API call that undoes it.",
    request_body = AdoptRequest,
    responses(
        (status = 200, description = "Adopted. `seeded_config_revision` is the parent's revision this tier started from, `null` if the parent had none.", body = AdoptResponse),
        (status = 400, description = "`parent_token` would travel over plain http beyond loopback.", body = crate::openapi::ErrorBody),
        (status = 409, description = "This controller runs HA, is already a slave, or has revision history.", body = crate::openapi::ErrorBody),
        (status = 500, description = "The local store failed.", body = crate::openapi::ErrorBody),
    )
)]
async fn adopt(State(state): State<AdoptState>, Json(req): Json<AdoptRequest>) -> Response {
    if state.config.ha.is_some() {
        // The role is a per-process cell; flipping it on one replica would
        // leave the others standalone. A replicated role change is not
        // built: start an HA slave tier with `--role slave` instead.
        return conflict(
            "adoption is not supported on an HA controller (the role flip is per node); \
             start the tier with --role slave instead",
        );
    }
    if let Err(why) = wayhouse_http::bearer::check_bearer_transport_global(
        "parent_url",
        &req.parent_url,
        req.parent_token.is_some(),
    ) {
        return (StatusCode::BAD_REQUEST, Json(ErrorResponse { error: why })).into_response();
    }
    // Claim the flip before the slow parent fetch. The gate waits for every direct
    // write that already passed its role check and keeps new ones out until the claim
    // is made, so the quiescence check cannot be outrun by a write; once the tier is a
    // slave no direct write can add history, and of several concurrent adoptions
    // exactly one gets past the role check below.
    let claim = state.role.adoption_gate().await;
    if state.role.get() == Role::Slave {
        return conflict("this tier is already a slave");
    }
    match is_quiescent(&state) {
        Ok(true) => {}
        Ok(false) => return conflict(HISTORY_MSG),
        Err(e) => return store_error_response(e),
    }
    state.role.set(Role::Slave);
    drop(claim);

    // In a task of its own: the server drops this handler when the client disconnects, and a
    // tier that is a slave but follows nobody can only be recovered by a restart.
    match tokio::spawn(follow(state, req)).await {
        Ok(resp) => resp,
        Err(e) => {
            tracing::error!(error = %e, "adoption failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// How long the first fetch may take before the answer goes out without it. The subscribe loop
/// seeds the tier later.
const SEED_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Seeds the claimed tier from its new parent and starts the two relays.
async fn follow(state: AdoptState, req: AdoptRequest) -> Response {
    let mut seeded_config_revision = None;
    let seed = crate::parent_client::fetch_initial(&req.parent_url, req.parent_token.as_deref());
    match tokio::time::timeout(SEED_TIMEOUT, seed)
        .await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("no answer within {SEED_TIMEOUT:?}")))
    {
        Ok(Some((revision, config))) => {
            seeded_config_revision = Some(revision);
            if let Err(e) = state.config.apply_relayed(config.into_bytes(), revision) {
                // Only this adoption flips Standalone to Slave, so the role is still the
                // one it claimed; the compare keeps a concurrent change from being undone.
                state.role.compare_and_set(Role::Slave, Role::Standalone);
                return store_error_response(e);
            }
        }
        Ok(None) => {}
        Err(e) => {
            // Not fatal: the role flip stays, and the subscribe loops spawned
            // below keep retrying — matching how a slave started via `--role
            // slave` behaves if the parent happens to be unreachable at boot.
            tracing::warn!(
                error = %e, parent = %req.parent_url,
                "could not reach the new parent at adoption time; will keep retrying via subscribe"
            );
        }
    }

    tracing::info!(parent = %req.parent_url, "adopted: this tier is now a slave");

    let parent_token = req.parent_token.as_deref().and_then(crate::fixed_token);
    tokio::spawn(crate::parent_client::run(
        req.parent_url.clone(),
        parent_token.clone(),
        state.config.clone(),
    ));
    tokio::spawn(crate::intent::relay::run(
        req.parent_url,
        parent_token,
        state.intent.clone(),
    ));

    (
        StatusCode::OK,
        Json(AdoptResponse {
            seeded_config_revision,
        }),
    )
        .into_response()
}

const HISTORY_MSG: &str =
    "adoption requires an empty (quiescent) controller — this tier already has its \
     own revision history that would need reconciling first (docs/10 \"Adoption\")";

/// `true` when neither store has any revision. A store that cannot be read is an
/// error, not history: the caller answers it as a store failure.
fn is_quiescent(state: &AdoptState) -> Result<bool, crate::store::StoreError> {
    Ok(state.config.store.current_revision()?.is_none()
        && state.intent.store.current_revision()?.is_none())
}

fn conflict(msg: &str) -> Response {
    (
        StatusCode::CONFLICT,
        Json(ErrorResponse { error: msg.into() }),
    )
        .into_response()
}

#[allow(clippy::needless_pass_by_value)] // used as a `map_err` callback, which hands the error over by value
fn store_error_response(e: crate::store::StoreError) -> Response {
    tracing::error!(error = %e, "store error during adoption");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(ErrorResponse {
            error: e.to_string(),
        }),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use axum::routing::get;
    use tower::ServiceExt;

    fn test_state() -> (AdoptState, tempfile::TempDir, tempfile::TempDir) {
        let config_dir = tempfile::tempdir().unwrap();
        let intent_dir = tempfile::tempdir().unwrap();
        let role = RoleHandle::new(Role::Standalone);
        let config_store = Arc::new(crate::store::Store::open(config_dir.path()).unwrap());
        let intent_store = Arc::new(crate::store::Store::open(intent_dir.path()).unwrap());
        let config = Arc::new(AppState::new(config_store, None, role.clone()));
        let intent = Arc::new(IntentState::new(intent_store, role.clone(), None));
        (
            AdoptState {
                role,
                config,
                intent,
                auth_token: None,
            },
            config_dir,
            intent_dir,
        )
    }

    /// A minimal mock parent controller: `GET /config` returns one revision.
    async fn spawn_mock_parent() -> String {
        async fn get_config() -> Response {
            (StatusCode::OK, [("X-Config-Revision", "7")], "pools: []").into_response()
        }
        let app = Router::new().route("/config", get(get_config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    /// Like [`spawn_mock_parent`], but answers `GET /config` only after `delay`.
    async fn spawn_slow_parent(delay: std::time::Duration) -> String {
        let app = Router::new().route(
            "/config",
            get(move || async move {
                tokio::time::sleep(delay).await;
                (StatusCode::OK, [("X-Config-Revision", "7")], "pools: []").into_response()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn an_adoption_whose_caller_disconnects_still_follows_the_parent() {
        let (state, _c, _i) = test_state();
        let config = state.config.clone();
        let parent_url = spawn_slow_parent(std::time::Duration::from_millis(300)).await;
        let app = router(state);
        let call = tokio::spawn(
            app.oneshot(
                HttpRequest::post("/admin/adopt")
                    .header("content-type", "application/json")
                    .body(Body::from(format!(r#"{{"parent_url":"{parent_url}"}}"#)))
                    .unwrap(),
            ),
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        call.abort(); // what hyper does when the client goes away

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while config.store.current_revision().unwrap().is_none() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the tier is a slave but never took the parent's config");
    }

    #[tokio::test]
    async fn a_parent_token_is_not_sent_over_plain_http() {
        let (state, _c, _i) = test_state();
        let role = state.role.clone();
        let resp = router(state)
            .oneshot(
                HttpRequest::post("/admin/adopt")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"parent_url":"http://203.0.113.9:9901","parent_token":"t"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(role.get(), Role::Standalone);
    }

    #[tokio::test]
    async fn concurrent_adoptions_flip_the_role_exactly_once() {
        let (state, _c, _i) = test_state();
        let parent_url = spawn_slow_parent(std::time::Duration::from_millis(200)).await;
        let app = router(state);
        let mut calls = Vec::new();
        for _ in 0..4 {
            let app = app.clone();
            let body = format!(r#"{{"parent_url":"{parent_url}"}}"#);
            calls.push(tokio::spawn(async move {
                app.oneshot(
                    HttpRequest::post("/admin/adopt")
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap()
                .status()
            }));
        }
        let mut statuses = Vec::new();
        for call in calls {
            statuses.push(call.await.unwrap());
        }
        let ok = statuses.iter().filter(|s| **s == StatusCode::OK).count();
        let conflicts = statuses
            .iter()
            .filter(|s| **s == StatusCode::CONFLICT)
            .count();
        assert_eq!((ok, conflicts), (1, 3), "{statuses:?}");
    }

    #[tokio::test]
    async fn adoption_waits_for_an_in_flight_direct_write() {
        let (state, _c, _i) = test_state();
        let role = state.role.clone();
        let config = state.config.clone();
        let parent_url = spawn_mock_parent().await;
        let app = router(state);

        // A direct write that has passed its role check but not yet committed.
        let in_flight = role.write_gate().await;
        let adopting = tokio::spawn(async move {
            app.oneshot(
                HttpRequest::post("/admin/adopt")
                    .header("content-type", "application/json")
                    .body(Body::from(format!(r#"{{"parent_url":"{parent_url}"}}"#)))
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(
            !adopting.is_finished(),
            "adoption must wait for the in-flight write"
        );

        config.store.put(b"pools: []".to_vec()).unwrap(); // the write commits
        drop(in_flight);
        assert_eq!(adopting.await.unwrap(), StatusCode::CONFLICT);
        assert_eq!(role.get(), Role::Standalone);
    }

    #[tokio::test]
    async fn adopting_an_empty_standalone_tier_flips_it_to_slave() {
        let (state, _c, _i) = test_state();
        let role = state.role.clone();
        let parent_url = spawn_mock_parent().await;
        let app = router(state);

        let resp = app
            .oneshot(
                HttpRequest::post("/admin/adopt")
                    .header("content-type", "application/json")
                    .body(Body::from(format!(r#"{{"parent_url":"{parent_url}"}}"#)))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["seeded_config_revision"], 7);
        assert_eq!(role.get(), Role::Slave);
    }

    #[tokio::test]
    async fn adopting_an_already_slave_tier_is_a_conflict() {
        let (state, _c, _i) = test_state();
        state.role.set(Role::Slave);
        let app = router(state);

        let resp = app
            .oneshot(
                HttpRequest::post("/admin/adopt")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"parent_url":"http://127.0.0.1:1"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn adopting_a_tier_with_existing_history_is_a_conflict() {
        let (state, _c, _i) = test_state();
        state.config.store.put(b"pools: []".to_vec()).unwrap();
        let app = router(state.clone());

        let resp = app
            .oneshot(
                HttpRequest::post("/admin/adopt")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"parent_url":"http://127.0.0.1:1"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        assert_eq!(
            state.role.get(),
            Role::Standalone,
            "a refused adoption must not flip the role"
        );
    }

    #[tokio::test]
    async fn adopting_an_ha_tier_is_refused_without_flipping_the_role() {
        let (state, _c, _i) = test_state();
        let (handle, _cluster, _dir) = crate::ha::test_support::single_node(1, "127.0.0.1:1").await;
        let state = AdoptState {
            config: Arc::new((*state.config).clone().with_ha(Some(handle))),
            ..state
        };
        let app = router(state.clone());

        let resp = app
            .oneshot(
                HttpRequest::post("/admin/adopt")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"parent_url":"http://127.0.0.1:1"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        assert_eq!(state.role.get(), Role::Standalone);
    }

    #[tokio::test]
    async fn after_adoption_a_direct_config_write_is_rejected() {
        let (state, _c, _i) = test_state();
        let config = state.config.clone();
        let parent_url = spawn_mock_parent().await;
        let app = router(state);

        app.oneshot(
            HttpRequest::post("/admin/adopt")
                .header("content-type", "application/json")
                .body(Body::from(format!(r#"{{"parent_url":"{parent_url}"}}"#)))
                .unwrap(),
        )
        .await
        .unwrap();

        // Exercise the actual config API's own gate, not just the role
        // value — this is what a real client hits.
        let config_router = crate::api::router((*config).clone());
        let resp = config_router
            .oneshot(
                HttpRequest::post("/config")
                    .body(Body::from("pools: []"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }
}
