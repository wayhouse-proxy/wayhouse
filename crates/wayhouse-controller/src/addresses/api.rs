//! `GET /tunnel/addresses` — the address table, with a staleness flag — plus
//! the pieces both registries share: [`claim_error_response`] (the one place
//! `ClaimError` becomes an HTTP status) and the daily stale warning.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Serialize;

use super::{is_stale, unix_secs, AddressBook, ClaimError, Network, Rejection};
use crate::ha::cluster_state::ClusterState;

#[derive(Clone)]
pub struct AddressesState {
    book: Arc<AddressBook>,
    /// Same posture as the registries: `None` leaves the API open.
    auth_token: Option<Arc<str>>,
    stale_after: Duration,
    /// Under HA the network is the one the cluster recorded, not the book's
    /// (the state machine hands the book the network with each entry).
    cluster: Option<Arc<ClusterState>>,
    /// The origins' registrations and the sealed secrets, to flag one with no usable tunnel key.
    peers: Option<(crate::peers::api::PeersState, crate::ui_data::UiStore)>,
}

impl AddressesState {
    pub fn new(book: Arc<AddressBook>, auth_token: Option<String>, stale_after: Duration) -> Self {
        AddressesState {
            book,
            auth_token: auth_token.map(Arc::from),
            stale_after,
            cluster: None,
            peers: None,
        }
    }

    /// Reads the origins' registrations and the sealed secrets to flag an origin whose tunnel
    /// key is missing.
    pub fn with_peers(
        mut self,
        peers: crate::peers::api::PeersState,
        secrets: crate::ui_data::UiStore,
    ) -> Self {
        self.peers = Some((peers, secrets));
        self
    }

    /// True when `name` is registered as an origin whose tunnel key is missing: it names none
    /// (stored before keys were mandatory) or the secret it names is gone. Both still replay,
    /// and every proxy skips them.
    fn keyless(&self, role: super::Role, name: &str) -> bool {
        use crate::ui_data::Kind;
        let Some((peers, secrets)) = &self.peers else {
            return false;
        };
        if role != super::Role::Origin {
            return false;
        }
        match peers.current_for(name) {
            Ok(Some(r)) => match r.psk_secret {
                None => true,
                Some(key) => matches!(secrets.get(Kind::ClusterSecret, &key), Ok(None)),
            },
            _ => false,
        }
    }

    /// Reports the cluster's recorded network instead of the book's own.
    pub fn with_cluster(mut self, cluster: Arc<ClusterState>) -> Self {
        self.cluster = Some(cluster);
        self
    }

    fn network(&self) -> Option<Network> {
        match &self.cluster {
            Some(cluster) => cluster.network().ok().flatten().flatten(),
            None => self.book.network(),
        }
    }
}

/// The OpenAPI path of the tunnel address route.
#[derive(utoipa::OpenApi)]
#[openapi(
    paths(list),
    tags((name = "Tunnel", description = "WireGuard tunnel addresses and keys.")),
)]
pub(crate) struct AddressesDoc;

pub fn router(state: AddressesState) -> Router {
    let routes = Router::new()
        .route("/tunnel/addresses", get(list))
        .route_layer(axum::middleware::from_fn_with_state(
            wayhouse_http::server::BearerAuth::new(state.auth_token.as_deref()),
            wayhouse_http::server::require_bearer,
        ));
    wayhouse_http::protocol::gate(routes, "controller").with_state(state)
}

#[derive(Serialize)]
struct ErrorBody {
    error: String,
}

/// `409` address held / owner has a different one / public key held by another name, `422` invalid address, no
/// network configured, backends off the claimed address or an unparsable
/// replicated network, `503` network
/// exhausted, book full or registries still initializing, `500` storage.
pub fn claim_error_response(e: &ClaimError) -> Response {
    let status = match e {
        ClaimError::Rejected(r) => match r {
            Rejection::Held { .. }
            | Rejection::OwnerHasDifferent { .. }
            | Rejection::PubkeyHeld { .. } => StatusCode::CONFLICT,
            Rejection::OutsideNetwork { .. }
            | Rejection::NotHost(_)
            | Rejection::NoNetwork
            | Rejection::BackendHost(_)
            | Rejection::InvalidNetwork(_) => StatusCode::UNPROCESSABLE_ENTITY,
            Rejection::Exhausted { .. } | Rejection::Full { .. } | Rejection::NotInitialized => {
                StatusCode::SERVICE_UNAVAILABLE
            }
        },
        ClaimError::Storage(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (
        status,
        Json(ErrorBody {
            error: e.to_string(),
        }),
    )
        .into_response()
}

/// One allocated tunnel address.
#[derive(Serialize, utoipa::ToSchema)]
struct EntryOut {
    /// Who holds it: `origin` (a game host's agent) or `proxy`.
    #[schema(value_type = String, example = "origin")]
    role: super::Role,
    /// The owner's name.
    #[schema(example = "game-host-1")]
    name: String,
    /// The tunnel address.
    #[schema(example = "fd49:89c1:4b5e:60::2")]
    address: String,
    /// When the owner first registered, Unix seconds.
    first_seen: u64,
    /// When it last registered, Unix seconds.
    last_seen: u64,
    /// Not re-registered for longer than `--tunnel-stale-after`.
    stale: bool,
    /// An origin whose tunnel key is missing: it registered without one (before keys were
    /// mandatory) or the secret it names was deleted. Proxies skip it, so it is not reachable.
    /// Re-enroll it to give it a key.
    keyless: bool,
}

/// The tunnel address book.
#[derive(Serialize, utoipa::ToSchema)]
struct ListOut {
    /// The network addresses are allocated from, or `null` in pin-only mode.
    #[schema(example = "fd49:89c1:4b5e:60::/64")]
    network: Option<String>,
    /// How many addresses are allocated.
    allocated: usize,
    /// How many the network holds, or `null` without one.
    capacity: Option<u64>,
    /// The allocations.
    entries: Vec<EntryOut>,
}

#[utoipa::path(
    get, path = "/tunnel/addresses", tag = "Tunnel",
    summary = "List the allocated tunnel addresses",
    description = "Every tunnel address the controller handed to an origin or a proxy, with when it was first and last seen. \
`stale` is true when an owner has not re-registered for longer than `--tunnel-stale-after` (default 14 days; `0` \
disables it). Without `--tunnel-network` the controller only checks that pinned addresses are unique, so `network` is \
`null`. This route is gated on the `x-wayhouse-protocol` header: an other-major caller gets `426`. See the Manual \
page \"Reach origins over WireGuard\".",
    responses(
        (status = 200, description = "The address book.", body = ListOut),
        (status = 426, description = "The caller speaks an incompatible protocol major.", body = crate::openapi::ErrorBody),
        (status = 500, description = "The address store failed.", body = crate::openapi::ErrorBody),
    )
)]
async fn list(State(state): State<AddressesState>) -> Response {
    let entries = match state.book.entries() {
        Ok(e) => e,
        Err(e) => return claim_error_response(&e),
    };
    let now = unix_secs();
    let network = state.network();
    let out = ListOut {
        network: network.map(|n| n.to_string()),
        allocated: entries.len(),
        capacity: network.map(|n| n.capacity()),
        entries: entries
            .into_iter()
            .map(|e| EntryOut {
                keyless: state.keyless(e.role, &e.name),
                stale: is_stale(&e.assignment, now, state.stale_after),
                role: e.role,
                name: e.name,
                address: e.assignment.address.to_string(),
                first_seen: e.assignment.first_seen,
                last_seen: e.assignment.last_seen,
            })
            .collect(),
    };
    Json(out).into_response()
}

/// The `role/name (address)` of every owner not re-registered for over
/// `stale_after`.
fn stale_owners(book: &AddressBook, stale_after: Duration, now: u64) -> Vec<String> {
    let entries = match book.entries() {
        Ok(entries) => entries,
        Err(e) => {
            tracing::warn!(error = %e, "could not read the tunnel address book to check for stale owners");
            return Vec::new();
        }
    };
    entries
        .iter()
        .filter(|e| is_stale(&e.assignment, now, stale_after))
        .map(|e| format!("{}/{} ({})", e.role, e.name, e.assignment.address))
        .collect()
}

fn stale_message(stale: &[String], stale_after: Duration) -> String {
    format!(
        "{} tunnel address(es) not re-registered for over {:?}; DELETE the registration to \
         free one: {:?}",
        stale.len(),
        stale_after,
        stale.iter().take(10).collect::<Vec<_>>()
    )
}

/// Logs one `WARN` naming up to ten stale owners; returns how many there are.
pub fn warn_stale(book: &AddressBook, stale_after: Duration, now: u64) -> usize {
    let stale = stale_owners(book, stale_after, now);
    if !stale.is_empty() {
        tracing::warn!("{}", stale_message(&stale, stale_after));
    }
    stale.len()
}

/// The stale warning, if one is due: only the HA leader warns (every replica
/// holds the same book, so one `WARN` per cluster is enough), and only when
/// some owner is stale.
pub fn stale_warning_due(
    is_leader: bool,
    book: &AddressBook,
    stale_after: Duration,
    now: u64,
) -> Option<String> {
    if !is_leader {
        return None;
    }
    let stale = stale_owners(book, stale_after, now);
    (!stale.is_empty()).then(|| stale_message(&stale, stale_after))
}

/// Logs the stale warning now and then every 24 h while `is_leader` says so
/// (always `true` without HA). Does nothing when `stale_after` is zero.
pub async fn stale_warning_loop(
    book: Arc<AddressBook>,
    stale_after: Duration,
    is_leader: impl Fn() -> bool,
) {
    if stale_after.is_zero() {
        return;
    }
    let mut tick = tokio::time::interval(Duration::from_secs(24 * 3600));
    loop {
        tick.tick().await; // the first tick is immediate
        if let Some(message) = stale_warning_due(is_leader(), &book, stale_after, unix_secs()) {
            tracing::warn!("{message}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::addresses::{Network, Role};
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use tower::ServiceExt;

    fn state(token: Option<&str>) -> (AddressesState, Arc<AddressBook>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let book = Arc::new(
            AddressBook::open(dir.path(), Some(Network::parse("10.60.0.0/24").unwrap())).unwrap(),
        );
        let s = AddressesState::new(
            book.clone(),
            token.map(str::to_string),
            Duration::from_secs(86400),
        );
        (s, book, dir)
    }

    async fn get_json(app: Router, auth: Option<&str>) -> (StatusCode, serde_json::Value) {
        let mut req =
            HttpRequest::get("/tunnel/addresses").header(wayhouse_http::protocol::HEADER, "1.0");
        if let Some(a) = auth {
            req = req.header("authorization", a);
        }
        let resp = app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }

    /// A registration stored before keys were mandatory still replays, and so does one whose key
    /// was deleted since; proxies skip both.
    #[tokio::test]
    async fn an_origin_with_no_usable_tunnel_key_is_flagged_keyless() {
        use crate::ui_data::{Kind, UiOp, UiStore};
        let (s, book, d) = state(None);
        let peers = crate::peers::api::PeersState::new(
            Arc::new(crate::store::Store::open(&d.path().join("peers")).unwrap()),
            None,
            book.clone(),
        );
        let db = crate::kv::Db::open(d.path().join("ui")).unwrap();
        let secrets = UiStore::open(&db).unwrap();
        let ring = wayhouse_secrets::Keyring::parse("AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=")
            .unwrap();
        let sealed_name = wayhouse_enroll::psk_secret_name("sealed");
        let sealed = ring
            .seal_cluster_rev(&sealed_name, wayhouse_enroll::generate_psk().as_bytes(), 1)
            .unwrap();
        secrets
            .apply_local(&UiOp::Put {
                kind: Kind::ClusterSecret,
                name: sealed_name.clone(),
                value: serde_json::json!({
                    "key_id": sealed.key_id, "nonce": sealed.nonce,
                    "ciphertext": sealed.ciphertext, "set_at": 1, "rev": 1, "actor": "test",
                }),
            })
            .unwrap();
        let reg = |name: &str, key: Option<String>| crate::peers::PeerRegistration {
            name: name.into(),
            pubkey: crate::registry::test_pubkey(name),
            endpoint: None,
            backends: vec![],
            tunnel_address: None,
            psk_secret: key,
        };
        for r in [
            reg("old", None),
            reg("sealed", Some(sealed_name)),
            reg("deleted", Some(wayhouse_enroll::psk_secret_name("deleted"))),
        ] {
            book.claim(Role::Origin, &r.name, None, unix_secs())
                .unwrap();
            peers.register_applied(&r, None).unwrap();
        }
        book.claim(Role::Origin, "unregistered", None, unix_secs())
            .unwrap();
        let (_, body) = get_json(router(s.with_peers(peers, secrets)), None).await;
        let keyless = |n: &str| {
            body["entries"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["name"] == n)
                .unwrap()["keyless"]
                .clone()
        };
        assert_eq!(keyless("old"), true, "names no key");
        assert_eq!(keyless("deleted"), true, "names a key that is gone");
        assert_eq!(keyless("sealed"), false);
        assert_eq!(
            keyless("unregistered"),
            false,
            "no registration, nothing to skip"
        );
    }

    #[tokio::test]
    async fn the_table_lists_owners_with_counts_and_the_stale_flag() {
        let (s, book, _d) = state(None);
        // One fresh, one last seen long ago.
        book.claim(Role::Origin, "fresh", None, unix_secs())
            .unwrap();
        book.claim(Role::Proxy, "old", None, 1).unwrap();
        let (status, body) = get_json(router(s), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["network"], "10.60.0.0/24");
        assert_eq!(body["allocated"], 2);
        assert_eq!(body["capacity"], 254);
        let entries = body["entries"].as_array().unwrap();
        let find = |n: &str| entries.iter().find(|e| e["name"] == n).unwrap();
        assert_eq!(find("fresh")["stale"], false);
        assert_eq!(find("old")["stale"], true);
        assert_eq!(find("old")["role"], "proxy");
        assert_eq!(find("fresh")["address"], "10.60.0.1");
    }

    #[tokio::test]
    async fn the_table_requires_the_bearer_token_when_one_is_configured() {
        let (s, _book, _d) = state(Some("secret"));
        let (status, _) = get_json(router(s.clone()), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = get_json(router(s), Some("Bearer secret")).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[test]
    fn claim_errors_map_to_the_documented_statuses() {
        use std::net::IpAddr;
        let a: IpAddr = "10.60.0.1".parse().unwrap();
        let net = Network::parse("10.60.0.0/24").unwrap();
        let status = |r: Rejection| claim_error_response(&ClaimError::Rejected(r)).status();
        assert_eq!(
            status(Rejection::Held {
                address: a,
                role: Role::Origin,
                name: "x".into()
            }),
            StatusCode::CONFLICT
        );
        assert_eq!(
            status(Rejection::OwnerHasDifferent {
                role: Role::Origin,
                name: "x".into(),
                have: a,
                requested: a
            }),
            StatusCode::CONFLICT
        );
        assert_eq!(
            status(Rejection::OutsideNetwork {
                address: a,
                network: net
            }),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            status(Rejection::NotHost(a)),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            status(Rejection::NoNetwork),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            status(Rejection::Exhausted {
                network: net,
                allocated: 254,
                capacity: 254
            }),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            status(Rejection::Full { allocated: 3 }),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            status(Rejection::BackendHost("backend is elsewhere".into())),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            status(Rejection::InvalidNetwork("bad".into())),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            status(Rejection::NotInitialized),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            claim_error_response(&ClaimError::Storage("x".into())).status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[test]
    fn warn_stale_counts_only_stale_owners() {
        let (_s, book, _d) = state(None);
        book.claim(Role::Origin, "fresh", None, 100_000).unwrap();
        book.claim(Role::Origin, "old", None, 1).unwrap();
        assert_eq!(warn_stale(&book, Duration::from_secs(86400), 100_000), 1);
        assert_eq!(warn_stale(&book, Duration::ZERO, 100_000), 0);
    }

    #[test]
    fn the_stale_warning_is_leader_only() {
        let (_s, book, _d) = state(None);
        book.claim(Role::Origin, "old", None, 1).unwrap();
        let stale_after = Duration::from_secs(86400);
        assert_eq!(stale_warning_due(false, &book, stale_after, 100_000), None);
        let due = stale_warning_due(true, &book, stale_after, 100_000).unwrap();
        assert!(due.contains("origin/old"), "{due}");
        // A leader with nothing stale has nothing to say.
        assert_eq!(
            stale_warning_due(true, &book, Duration::ZERO, 100_000),
            None
        );
    }

    #[tokio::test]
    async fn tunnel_addresses_rejects_other_major() {
        let (s, _book, _d) = state(None);
        let resp = router(s)
            .oneshot(
                HttpRequest::get("/tunnel/addresses")
                    .header(wayhouse_http::protocol::HEADER, "2.0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UPGRADE_REQUIRED);
    }
}
