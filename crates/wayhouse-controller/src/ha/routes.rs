//! `/raft/append`, `/raft/vote`, `/raft/snapshot` (plus `/raft/whoami` and
//! `/raft/pre-ha`, read-only) — the inbound side of
//! `crate::ha::network`'s outbound calls. Gated by the same peer-only
//! `--ha-token` `crate::ha::HaHandle` carries, via the shared
//! [`wayhouse_http::server::require_bearer`] middleware.

use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use openraft::raft::{AppendEntriesRequest, InstallSnapshotRequest, VoteRequest};

use super::{HaHandle, NodeId};

/// `/raft/vote` carries a term, a node id and a log id.
const MAX_VOTE_BODY: usize = 64 * 1024;
/// `/raft/snapshot` chunks are 256 KiB of bytes (`raft_config`), which JSON
/// writes as a number array, a few times larger.
const MAX_SNAPSHOT_BODY: usize = 4 * 1024 * 1024;
/// `/raft/append` can carry a whole pre-HA import as one entry, so it keeps the
/// big limit.
const MAX_APPEND_BODY: usize = 32 * 1024 * 1024;

pub fn router(ha: Arc<HaHandle>) -> Router {
    let routes = Router::new()
        .route(
            "/raft/append",
            post(append).layer(DefaultBodyLimit::max(MAX_APPEND_BODY)),
        )
        .route(
            "/raft/vote",
            post(vote).layer(DefaultBodyLimit::max(MAX_VOTE_BODY)),
        )
        .route(
            "/raft/snapshot",
            post(snapshot).layer(DefaultBodyLimit::max(MAX_SNAPSHOT_BODY)),
        )
        .route("/raft/whoami", get(whoami))
        .route("/raft/pre-ha", get(pre_ha));
    // Raft shares the protocol-header gate: changing an RPC payload type is a
    // breaking wire change (protocol major bump). Auth is the outer layer, so an
    // unauthenticated request never reaches the gate (which logs and counts mismatches).
    wayhouse_http::protocol::gate(routes, "raft")
        .layer(axum::middleware::from_fn_with_state(
            wayhouse_http::server::BearerAuth::maybe_rotating(ha.ha_token.clone()),
            wayhouse_http::server::require_bearer,
        ))
        .with_state(ha)
}

/// Who this node is and what it holds: the leader of a fresh cluster asks every
/// voter before choosing the pre-HA data to import (`ha::init`), and member
/// changes check an address answers with the id they expect.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct Whoami {
    pub node_id: NodeId,
    /// No Raft log entry yet (a node that has never been part of a cluster).
    pub log_empty: bool,
    pub pre_ha: super::import::PreHaSummary,
    /// How far this build takes part in plugin replication ([`PLUGIN_SUPPORT`]); `0` for a
    /// build that predates it (the field is absent in its answer).
    #[serde(default)]
    pub plugin_support: u32,
    /// Ids of the plugin secret keys this node holds (never key material).
    #[serde(default)]
    pub secret_key_ids: Vec<String>,
    /// Whether this build decodes ACME entries ([`ACME_SUPPORT`]); `0` for a build that
    /// predates them.
    #[serde(default)]
    pub acme_support: u32,
    /// Whether this build decodes config trials ([`CONFIRM_SUPPORT`]); `0` for a build that
    /// predates them.
    #[serde(default)]
    pub confirm_support: u32,
    /// Whether this build decodes UI data entries ([`UI_SUPPORT`]); `0` for a build that
    /// predates them.
    #[serde(default)]
    pub ui_support: u32,
}

/// The config trial replication level this build speaks (`2` adds `PromoteTrial`; `1`:
/// `Config.trial`, `ConfirmConfig` and `RevertConfig`).
pub const CONFIRM_SUPPORT: u32 = 2;

/// The level that decodes ending a trial (confirm, revert): level `1` builds can, and must not
/// be shut out of that while the fleet upgrades.
pub const CONFIRM_DECODE_SUPPORT: u32 = 1;

/// The UI data replication level this build speaks (`11` adds console sessions (`Kind::UiSession`, `SessionCreate`, `SessionTouch`), `10` adds dashboard revisions and `RenameDashboard`, `9` adds pool controller codes, `8` adds controller codes (node id, join proof), `7` adds per-origin tokens (`Kind::OriginToken`), `6` adds enrollment codes and `Redeem`, `5` adds the cluster secret rewrap, `4` adds cluster secrets, `3` adds operator node tags, `2` adds
/// feature-flag overrides; `1`: dashboards, themes, saved filters, the
/// form layout override and the deployment defaults).
pub const UI_SUPPORT: u32 = 11;

/// The ACME replication level this build speaks (`1`: sites, account, certificates; `2` adds
/// gateways, `3` adds `challenge_zone` on sites, `4` adds HTTP-01 sites and challenge answers,
/// `5` adds `AcmeOp::Rewrap` for a key rotation).
pub const ACME_SUPPORT: u32 = 5;

/// The plugin replication level this build speaks (a node without plugins, started without
/// `--plugins` or as a slave, reports `0` instead, so the install gate refuses while it is a
/// member): `1` replicated installs and state, `2`
/// adds module blob replication (`/raft/plugin-blob`), `3` adds webhooks
/// (`PluginSetWebhook`, `/raft/plugin-hook`), `4` adds port routes (`PluginState.port_routes` and the clock that
/// quarantine counts from), `5` adds the plugin manifest and capability bindings (ABI 0.2) and `PluginSetConfig`, `6` adds `PluginSetSuspended`, `7` adds ABI 0.3 (route `kind` in the replicated route sets and the `backends` capability in approvals; an older node would refuse them), `8` adds ABI 0.4 (the `fleet_nodes` capability in approvals). A leader proposes a new plugin install, a
/// config edit or a webhook change, only when every member reports at least this.
pub const PLUGIN_SUPPORT: u32 = 8;

async fn whoami(State(ha): State<Arc<HaHandle>>) -> impl IntoResponse {
    Json(Whoami {
        node_id: ha.node_id,
        log_empty: ha.raft.metrics().borrow().last_log_index.is_none(),
        pre_ha: ha.pre_ha.summary,
        plugin_support: if ha.plugins_enabled {
            PLUGIN_SUPPORT
        } else {
            0
        },
        secret_key_ids: ha.secret_keys.current().key_ids(),
        acme_support: ACME_SUPPORT,
        confirm_support: CONFIRM_SUPPORT,
        ui_support: UI_SUPPORT,
    })
}

/// This node's set-aside pre-HA data, `404` when it has none.
async fn pre_ha(State(ha): State<Arc<HaHandle>>) -> Response {
    let local = ha.pre_ha.clone();
    let node_id = ha.node_id;
    let read = tokio::task::spawn_blocking(move || {
        super::import::read_pre_ha(&local.data_dir, local.network, node_id)
    })
    .await;
    match read {
        Ok(Ok(Some(content))) => Json(content).into_response(),
        Ok(Ok(None)) => StatusCode::NOT_FOUND.into_response(),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn vote(
    State(ha): State<Arc<HaHandle>>,
    Json(req): Json<VoteRequest<NodeId>>,
) -> impl IntoResponse {
    Json(ha.raft.vote(req).await)
}

async fn append(
    State(ha): State<Arc<HaHandle>>,
    Json(req): Json<AppendEntriesRequest<super::TypeConfig>>,
) -> impl IntoResponse {
    Json(ha.raft.append_entries(req).await)
}

async fn snapshot(
    State(ha): State<Arc<HaHandle>>,
    Json(req): Json<InstallSnapshotRequest<super::TypeConfig>>,
) -> impl IntoResponse {
    Json(ha.raft.install_snapshot(req).await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ha::test_support::single_node;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    async fn post_bytes(app: &Router, path: &str, len: usize) -> StatusCode {
        let body = format!("\"{}\"", "x".repeat(len));
        app.clone()
            .oneshot(
                Request::post(path)
                    .header(wayhouse_http::protocol::HEADER, "1.0")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn each_raft_route_has_its_own_body_limit() {
        let (ha, _cluster, _dir) = single_node(1, "127.0.0.1:1").await;
        let app = router(ha);
        // Over the limit: refused before the body is parsed.
        for (path, limit) in [
            ("/raft/vote", MAX_VOTE_BODY),
            ("/raft/snapshot", MAX_SNAPSHOT_BODY),
            ("/raft/append", MAX_APPEND_BODY),
        ] {
            assert_eq!(
                post_bytes(&app, path, limit + 1).await,
                StatusCode::PAYLOAD_TOO_LARGE,
                "{path}"
            );
        }
        // Under the limit it is read (and then rejected as malformed JSON for the type).
        assert_eq!(
            post_bytes(&app, "/raft/vote", 1024).await,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }

    async fn whoami_of(ha: Arc<HaHandle>) -> Whoami {
        let resp = router(ha)
            .oneshot(
                Request::get("/raft/whoami")
                    .header(wayhouse_http::protocol::HEADER, "1.0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 16)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn a_member_without_plugins_reports_no_plugin_support() {
        let (with, _cluster, _dir) = single_node(1, "127.0.0.1:1").await;
        assert_eq!(whoami_of(with.clone()).await.plugin_support, PLUGIN_SUPPORT);
        let without = Arc::new(HaHandle {
            raft: with.raft.clone(),
            node_id: with.node_id,
            ha_token: None,
            forward: with.forward.clone(),
            pre_ha: with.pre_ha.clone(),
            secret_keys: with.secret_keys.clone(),
            plugins_enabled: false,
        });
        assert_eq!(whoami_of(without).await.plugin_support, 0);
    }

    #[tokio::test]
    async fn auth_runs_before_the_protocol_gate() {
        let (ha, _cluster, _dir) = single_node(1, "127.0.0.1:1").await;
        let ha = Arc::new(HaHandle {
            raft: ha.raft.clone(),
            node_id: ha.node_id,
            ha_token: crate::fixed_token(&"t".repeat(32)),
            forward: ha.forward.clone(),
            pre_ha: ha.pre_ha.clone(),
            secret_keys: ha.secret_keys.clone(),
            plugins_enabled: ha.plugins_enabled,
        });
        let resp = router(ha)
            .oneshot(
                Request::get("/raft/whoami")
                    .header(wayhouse_http::protocol::HEADER, "2.0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn raft_route_rejects_other_major() {
        let (ha, _cluster, _dir) = single_node(1, "127.0.0.1:1").await;
        let resp = router(ha)
            .oneshot(
                Request::get("/raft/whoami")
                    .header(wayhouse_http::protocol::HEADER, "2.0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UPGRADE_REQUIRED);
    }
}
