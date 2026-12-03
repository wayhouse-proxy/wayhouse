//! The registry core both tunnel registries share — `/peers` (origins,
//! [`crate::peers`]) and `/proxy-peers` (proxies, [`crate::proxy_peers`]).
//! Each is **per-name latest-write-wins state** on top of
//! [`crate::store::Store`]'s append-only log (what a subscriber catches up
//! on) plus one sibling `kv` tree, `current`, in the same database (opened
//! via `Store::db`), mapping `name -> latest revision number` so `GET` needn't
//! scan the log.
//!
//! The log entry and its `current` move land in **one** transaction
//! ([`RegistryState::register_applied`] / [`RegistryState::remove_applied`]),
//! and with a Raft index the store's `applied_index` joins it too, so a
//! replayed apply step is a no-op ("Crash-idempotent apply",
//! `docs/deep-dive/topics/controller-ha.md`).
//!
//! Under HA ([`RegistryState::with_ha`]) the write handlers never write
//! either store: they propose through Raft and the state machine applies
//! (see [`ha`]); reads are served from the local replica either way.
//!
//! The two registries differ only in their registration type (the
//! [`Registration`] trait), their address-book [`Role`] and their route
//! prefix, which `crate::peers::api` / `crate::proxy_peers::api` supply.

use std::convert::Infallible;
use std::marker::PhantomData;
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError};

use axum::extract::{OriginalUri, Path, Query, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Extension;
use axum::{Json, Router};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc};
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::StreamExt;
use tracing::Instrument;
use wayhouse_http::peers::receiver_supports;
use wayhouse_http::protocol::PeerProtocol;

use crate::addresses::api::claim_error_response;
use crate::addresses::{expand_backends, unix_secs, AddressBook, ClaimError, Rejection, Role};
use crate::ha::client::ForwardHeaders;
use crate::store::{Applied, RevisionBytes, SiblingWrite, Store, StoreError};

mod ha;

pub use ha::{canonical_addr, is_unchanged, normalize, RegistryHa, TOUCH_AFTER};

/// What one lease-expiry attempt ([`RegistryState::expire`]) did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expiry {
    /// Released; the address freed, if the owner held one.
    Released(Option<IpAddr>),
    /// The owner was seen again since the cutoff; nothing changed.
    NotExpired,
    /// Nothing is registered under that name any more.
    Gone,
}

const UPDATES_CAPACITY: usize = 64;

/// How many writes a registry takes between log compactions
/// ([`RegistryState::compact`]). A compaction scans the log, which holds one
/// entry per name plus what the writes since the last compaction added, so
/// this is also (roughly) the slack the log carries over its floor.
const COMPACT_EVERY: u64 = 1024;

/// How often a read re-reads `current` when the revision it named has just
/// been superseded and compacted away.
const CURRENT_READ_ATTEMPTS: usize = 4;

/// What a registrant says about the config documents it can take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfigSchemaReport {
    /// Newest `schema_version` it understands.
    pub max: u32,
    /// Seconds a registration counts after its last (re-)registration.
    pub live_for: u64,
}

/// One registry's registration type — what `POST` takes, what `current`
/// points at and what every subscriber event carries.
pub trait Registration:
    Serialize + DeserializeOwned + Clone + PartialEq + Send + Sync + 'static
{
    /// The address-book role every registration of this type claims as.
    const ROLE: Role;
    /// The registration's stable identity (the `current` key).
    fn name(&self) -> &str;
    /// The registrant's WireGuard public key, base64. One key belongs to one
    /// name: a second name presenting it is refused (#311).
    fn pubkey(&self) -> &str;
    /// The tunnel address the registration pins, if it names one.
    fn requested_address(&self) -> Option<IpAddr>;
    /// The fronted backends, expanded against the granted address before
    /// storing — `None` for a type that has none.
    fn backends_mut(&mut self) -> Option<&mut Vec<String>>;
    /// Records the granted tunnel address in the stored registration.
    fn set_tunnel_address(&mut self, a: IpAddr);
    /// Rejects a malformed submission before it reaches the store.
    fn validate(&self) -> Result<(), String>;
    /// The registrant's own dial-out endpoint, stored as given — `None` for
    /// a type (or a registration) without one. The unchanged check compares
    /// it as a parsed address when it parses.
    fn endpoint_mut(&mut self) -> Option<&mut String> {
        None
    }
    /// The config schema this registrant supports and how long (seconds) a
    /// registration stays live, for the config gate; `None` for a type that
    /// reports none.
    fn config_schema(&self) -> Option<ConfigSchemaReport> {
        None
    }
    /// The Raft entry that registers `self`, stamped with the proposing
    /// leader's clock.
    fn register_request(self, now: u64) -> crate::ha::WriteRequest;
}

/// Longest registration name.
pub(crate) const NAME_MAX: usize = 64;

/// Names a registration may carry: 1-64 of `[A-Za-z0-9._-]`, and not
/// `subscribe`, which the `{base}/subscribe` route shadows (#310, #311). Keeps
/// control characters out of logs and the name addressable in `GET`/`DELETE`.
pub(crate) fn validate_name(name: &str) -> Result<(), String> {
    let well_formed = !name.is_empty()
        && name.len() <= NAME_MAX
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if !well_formed {
        return Err(format!(
            "name must be 1-{NAME_MAX} ASCII letters, digits, '.', '_' or '-'"
        ));
    }
    if name == "subscribe" {
        return Err("name \"subscribe\" is reserved".into());
    }
    Ok(())
}

/// A valid, per-name WireGuard key for tests, so registrations do not collide on
/// the one-key-one-name rule.
#[cfg(test)]
pub(crate) fn test_pubkey(name: &str) -> String {
    use base64::Engine;
    let mut key = [7u8; 32];
    for (i, b) in name.bytes().enumerate() {
        key[i % 32] = key[i % 32].wrapping_mul(31).wrapping_add(b);
    }
    base64::engine::general_purpose::STANDARD.encode(key)
}

/// The words one registry's responses and logs use.
struct Wording {
    /// In `malformed {noun} registration` / `no {noun} registered as`.
    noun: &'static str,
    /// In `registered a {kind}` / `released a {kind}`.
    kind: &'static str,
    /// The registry's name in log lines.
    log: &'static str,
}

fn wording(role: Role) -> Wording {
    match role {
        Role::Origin => Wording {
            noun: "peer",
            kind: "backend peer",
            log: "peers",
        },
        Role::Proxy => Wording {
            noun: "proxy",
            kind: "proxy peer",
            log: "proxy-peers",
        },
    }
}

/// Most concurrent subscribe streams per registry. A fleet has one per proxy, far below this.
const MAX_SUBSCRIBERS: usize = 1024;
/// Revisions read from the store per catch-up page.
const CATCH_UP_PAGE: usize = 256;

#[derive(Clone)]
pub struct RegistryState<R: Registration> {
    pub(crate) store: Arc<Store>,
    /// `name -> latest revision number` (big-endian `u64`), a sibling tree
    /// in the same `kv` database `store` opened — see `Store::db`'s doc
    /// and `crate::api::AppState::stage`'s identical pattern.
    current: crate::kv::Tree,
    pub(crate) updates: broadcast::Sender<u64>,
    /// One permit per live `{base}/subscribe` stream ([`MAX_SUBSCRIBERS`]); past the cap a
    /// stream is refused with `503`.
    subscribers: Arc<tokio::sync::Semaphore>,
    /// Bearer token every request must present, or `None` to leave the API
    /// open — same posture as `crate::api::AppState`'s and
    /// `crate::intent::api::IntentState`'s own `auth_token`.
    auth_token: Option<Arc<str>>,
    /// The shared tunnel-address book every registration claims from.
    book: Arc<AddressBook>,
    /// Serialises POST (claim -> register) against DELETE (check -> remove ->
    /// release) so a re-register can never interleave with a delete and leave
    /// a live registration whose address the book freed. Never held across an
    /// `.await`.
    write_lock: Arc<std::sync::Mutex<()>>,
    /// `Some` under HA: writes go through Raft ([`ha::RegistryHa`]); `None`
    /// keeps today's direct claim-and-register path.
    ha: Option<ha::RegistryHa>,
    /// The clock (unix seconds) a write proposed here is stamped with —
    /// [`unix_secs`] outside tests.
    now_fn: Arc<dyn Fn() -> u64 + Send + Sync>,
    /// Writes since the last compaction; starts due, so the first write
    /// after a start compacts a log a restart would otherwise leave long.
    writes_since_compaction: Arc<AtomicU64>,
    compact_every: u64,
    /// Which name holds which WireGuard key, rebuilt from `current` on open and
    /// on a snapshot install and kept in step by every applied write. Shared by
    /// clones, like the trees.
    pubkeys: Arc<std::sync::Mutex<PubkeyIndex>>,
    registration: PhantomData<R>,
}

/// `pubkey <-> name`, both ways, so a write can drop the name's old key.
#[derive(Default)]
struct PubkeyIndex {
    holder: std::collections::HashMap<String, String>,
    key_of: std::collections::HashMap<String, String>,
}

impl PubkeyIndex {
    fn set(&mut self, name: &str, pubkey: &str) {
        self.remove(name);
        self.holder.insert(pubkey.to_owned(), name.to_owned());
        self.key_of.insert(name.to_owned(), pubkey.to_owned());
    }

    fn remove(&mut self, name: &str) {
        if let Some(old) = self.key_of.remove(name) {
            self.holder.remove(&old);
        }
    }
}

impl<R: Registration> RegistryState<R> {
    pub fn new(store: Arc<Store>, auth_token: Option<String>, book: Arc<AddressBook>) -> Self {
        let (updates, _rx) = broadcast::channel(UPDATES_CAPACITY);
        let current = store
            .db()
            .open_tree("current")
            .unwrap_or_else(|e| panic!("opening the {} current tree: {e}", wording(R::ROLE).log));
        RegistryState {
            store,
            current,
            updates,
            subscribers: Arc::new(tokio::sync::Semaphore::new(MAX_SUBSCRIBERS)),
            auth_token: auth_token.map(Arc::from),
            book,
            write_lock: Arc::new(std::sync::Mutex::new(())),
            ha: None,
            now_fn: Arc::new(unix_secs),
            writes_since_compaction: Arc::new(AtomicU64::new(COMPACT_EVERY)),
            compact_every: COMPACT_EVERY,
            pubkeys: Arc::default(),
            registration: PhantomData,
        }
        .with_rebuilt_pubkeys()
    }

    /// Reloads the pubkey index from `current`.
    fn with_rebuilt_pubkeys(self) -> Self {
        self.rebuild_pubkeys();
        self
    }

    fn rebuild_pubkeys(&self) {
        let mut index = PubkeyIndex::default();
        match self.all_current() {
            Ok(regs) => {
                for reg in &regs {
                    index.set(reg.name(), reg.pubkey());
                }
            }
            Err(e) => tracing::error!(
                error = %e,
                registry = wording(R::ROLE).log,
                "reading the registry to index its public keys failed; duplicate keys go unchecked"
            ),
        }
        *self.pubkeys.lock().unwrap_or_else(PoisonError::into_inner) = index;
    }

    /// The name that holds `pubkey` if it is not `name` itself. A pure function
    /// of the registry's contents, so every replica applying the same log
    /// agrees on it.
    pub(crate) fn pubkey_holder(&self, pubkey: &str, name: &str) -> Option<String> {
        let index = self.pubkeys.lock().unwrap_or_else(PoisonError::into_inner);
        index.holder.get(pubkey).filter(|h| *h != name).cloned()
    }

    /// Compacts after every `writes` writes instead of the default (tests).
    pub fn with_compact_every(mut self, writes: u64) -> Self {
        self.compact_every = writes;
        self.writes_since_compaction = Arc::new(AtomicU64::new(writes));
        self
    }

    /// Routes this registry's writes through Raft (`Some`), or keeps them on
    /// the direct non-HA path (`None`). The state machine's own copy never
    /// gets one: it is the writer HA writes end up at.
    pub fn with_ha(mut self, ha: Option<ha::RegistryHa>) -> Self {
        self.ha = ha;
        self
    }

    /// Replaces the clock writes are stamped with (tests age `last_seen`).
    pub fn with_now_fn(mut self, now_fn: Arc<dyn Fn() -> u64 + Send + Sync>) -> Self {
        self.now_fn = now_fn;
        self
    }

    /// Logs `reg` as a new revision and points `current[reg.name()]` at it,
    /// in one transaction. With a Raft `index` the store's `applied_index`
    /// joins that transaction and a replayed index writes nothing
    /// ([`Applied::AlreadyApplied`]); `None` (non-HA) always writes.
    pub fn register_applied(&self, reg: &R, index: Option<u64>) -> Result<Applied, StoreError> {
        let bytes = serde_json::to_vec(reg).expect("a registration always serializes");
        let applied = self.append(bytes, reg.name(), true, index)?;
        if matches!(applied, Applied::Written(_)) {
            let mut idx = self.pubkeys.lock().unwrap_or_else(PoisonError::into_inner);
            idx.set(reg.name(), reg.pubkey());
        }
        Ok(applied)
    }

    /// Logs a tombstone for `name` and drops it from `current`, in one
    /// transaction — `index` as for [`RegistryState::register_applied`].
    pub fn remove_applied(&self, name: &str, index: Option<u64>) -> Result<Applied, StoreError> {
        let applied = self.append(tombstone_bytes(name), name, false, index)?;
        if matches!(applied, Applied::Written(_)) {
            let mut idx = self.pubkeys.lock().unwrap_or_else(PoisonError::into_inner);
            idx.remove(name);
        }
        Ok(applied)
    }

    /// The shared write: `bytes` as the next revision, plus `current[name]`
    /// set to it (`keep`) or removed.
    fn append(
        &self,
        bytes: RevisionBytes,
        name: &str,
        keep: bool,
        index: Option<u64>,
    ) -> Result<Applied, StoreError> {
        let current = |revision: u64| {
            vec![SiblingWrite {
                tree: &self.current,
                key: name.as_bytes().to_vec(),
                value: keep.then(|| revision.to_be_bytes().to_vec()),
            }]
        };
        let applied = match index {
            Some(index) => self.store.put_applied_with(bytes, index, &current)?,
            None => Applied::Written(self.store.put_with(bytes, &current)?),
        };
        if let Applied::Written(revision) = applied {
            let _ = self.updates.send(revision);
            if self.writes_since_compaction.fetch_add(1, Ordering::Relaxed) + 1
                >= self.compact_every
            {
                self.writes_since_compaction.store(0, Ordering::Relaxed);
                // The write is durable; a failed compaction only leaves the
                // log longer until the next one.
                match self.compact() {
                    Ok(0) => {}
                    Ok(dropped) => tracing::debug!(
                        dropped,
                        registry = wording(R::ROLE).log,
                        "compacted the registry log"
                    ),
                    Err(e) => tracing::warn!(
                        error = %e,
                        registry = wording(R::ROLE).log,
                        "compacting the registry log failed"
                    ),
                }
            }
        }
        Ok(applied)
    }

    /// Releases `name` like `DELETE` does, but only if its `last_seen` is
    /// still older than `last_seen_before` when the write lands, so a
    /// re-registration that gets in first wins. Under HA this proposes an
    /// `Expire` through Raft and must run on the leader (the lease sweeper
    /// checks that).
    pub async fn expire(&self, name: &str, last_seen_before: u64) -> Result<Expiry, String> {
        if let Some(ha) = &self.ha {
            return ha::expire::<R>(ha, name, last_seen_before).await;
        }
        let log = wording(R::ROLE).log;
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let seen = self.book.get(R::ROLE, name).map_err(|e| e.to_string())?;
        let known = seen.is_some() || self.has_current(name).map_err(|e| format!("{log}: {e}"))?;
        if !known {
            return Ok(Expiry::Gone);
        }
        if seen.is_some_and(|a| a.last_seen >= last_seen_before) {
            return Ok(Expiry::NotExpired);
        }
        self.remove_applied(name, None)
            .map_err(|e| format!("{log}: {e}"))?;
        let freed = self
            .book
            .release(R::ROLE, name)
            .map_err(|e| e.to_string())?;
        Ok(Expiry::Released(freed))
    }

    /// Drops every log entry a later one for the same name supersedes, so
    /// the log (and the Raft snapshot that carries it) holds one entry per
    /// name ever registered: its registration, or the tombstone that
    /// removed it. Returns how many entries were dropped.
    ///
    /// Revision numbers are never reassigned, so the log has gaps but a
    /// subscriber's `since` cursor stays meaningful: everything that changed
    /// after it is still there at its newest revision. Tombstones are kept
    /// on purpose: a subscriber holds its view across reconnects and replays
    /// from `since=0` (`wayhouse`'s `tunnel_client`), so one that missed a
    /// removal while disconnected must still be told. The cost is one small
    /// entry per name that ever existed, bounded by distinct names rather
    /// than by changes. `current` needs no update: it points at each name's
    /// newest registration, which is never dropped.
    pub fn compact(&self) -> Result<usize, StoreError> {
        self.store.compact(entry_name)
    }

    /// The current registration for `name`, if it has ever registered.
    pub fn current_for(&self, name: &str) -> Result<Option<R>, StoreError> {
        Ok(self.current_entry(name)?.map(|(_, reg)| reg))
    }

    /// [`RegistryState::current_for`] with the revision it was logged at.
    pub fn current_entry(&self, name: &str) -> Result<Option<(u64, R)>, StoreError> {
        // A write can supersede the revision `current` named and a
        // compaction drop it between the two reads; `current` already names
        // the newer one by then, so reading again finds it.
        for _ in 0..CURRENT_READ_ATTEMPTS {
            let Some(rev_bytes) = self.current.get(name.as_bytes())? else {
                return Ok(None);
            };
            let revision = decode_revision(&rev_bytes);
            if let Some(bytes) = self.store.get(revision)? {
                return Ok(Some((revision, decode_registration(&bytes))));
            }
        }
        Ok(None)
    }

    /// Whether `name` has a current registration (not removed).
    pub(crate) fn has_current(&self, name: &str) -> Result<bool, StoreError> {
        Ok(self.current.contains_key(name.as_bytes())?)
    }

    /// Every name's current registration, ordered by name.
    /// The lowest config `schema_version` any **live** registration supports, or
    /// `None` when none reports one. Live means re-registered (the address
    /// book's `last_seen`) within the registrant's own `live_for`; a stale
    /// entry is ignored and a deleted one is gone, so a decommissioned proxy
    /// cannot pin the minimum. `Ok(None)` is a successful read that found no
    /// live proxy; an unreadable registry is an `Err` (the gate fails closed).
    ///
    /// Under HA an unchanged re-registration refreshes `last_seen` only every
    /// [`TOUCH_AFTER`], so a live proxy would look stale `live_for` seconds after
    /// its last real change and the gate would open under it (#342): the window
    /// grows by that interval.
    pub fn min_live_config_schema(&self) -> Result<Option<u32>, String> {
        let slack = if self.ha.is_some() {
            TOUCH_AFTER.as_secs()
        } else {
            0
        };
        self.live_config_schema_floor(slack)
    }

    /// [`Self::min_live_config_schema`] with `slack` seconds added to every
    /// registrant's liveness window.
    pub(crate) fn live_config_schema_floor(&self, slack: u64) -> Result<Option<u32>, String> {
        let regs = self.all_current().map_err(|e| e.to_string())?;
        let now = (self.now_fn)();
        let mut floor: Option<u32> = None;
        for reg in &regs {
            let Some(report) = reg.config_schema() else {
                continue;
            };
            let seen = match self.book.get(R::ROLE, reg.name()) {
                Ok(Some(a)) => a.last_seen,
                Ok(None) => continue,
                Err(e) => return Err(e.to_string()),
            };
            if now.saturating_sub(seen) <= report.live_for.saturating_add(slack) {
                floor = Some(floor.map_or(report.max, |f| f.min(report.max)));
            }
        }
        Ok(floor)
    }

    pub(crate) fn all_current(&self) -> Result<Vec<R>, StoreError> {
        let mut out = Vec::new();
        for key in self.current.iter().keys() {
            let name = String::from_utf8_lossy(&key?).into_owned();
            if let Some((_, reg)) = self.current_entry(&name)? {
                out.push(reg);
            }
        }
        Ok(out)
    }
}

/// One registry as a Raft snapshot carries it: every revision at its number,
/// the `current` map and the store's `applied_index`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistrySnapshot {
    pub revisions: Vec<(u64, RevisionBytes)>,
    /// `name -> latest revision`, ordered by name.
    pub current: Vec<(String, u64)>,
    pub applied_index: Option<u64>,
}

impl<R: Registration> RegistryState<R> {
    /// An owned copy of the registry for a Raft snapshot. The caller must be
    /// the only writer (the state-machine worker).
    pub fn snapshot(&self) -> Result<RegistrySnapshot, StoreError> {
        let mut current = Vec::new();
        for item in self.current.iter() {
            let (name, rev_bytes) = item?;
            current.push((
                String::from_utf8_lossy(&name).into_owned(),
                decode_revision(&rev_bytes),
            ));
        }
        Ok(RegistrySnapshot {
            revisions: self.store.all_revisions()?,
            current,
            applied_index: self.store.applied_index()?,
        })
    }

    /// Replaces the log, the `current` map and `applied_index` by `snapshot`
    /// in one transaction (a Raft snapshot install), then wakes subscribers
    /// so they re-read from the replaced store.
    pub fn replace(&self, snapshot: &RegistrySnapshot) -> Result<(), StoreError> {
        let siblings = snapshot
            .current
            .iter()
            .map(|(name, revision)| SiblingWrite {
                tree: &self.current,
                key: name.as_bytes().to_vec(),
                value: Some(revision.to_be_bytes().to_vec()),
            })
            .collect();
        self.store.replace_all_with(
            &snapshot.revisions,
            snapshot.applied_index,
            &[&self.current],
            siblings,
        )?;
        self.rebuild_pubkeys();
        if let Some((revision, _)) = snapshot.revisions.last() {
            let _ = self.updates.send(*revision);
        }
        Ok(())
    }
}

fn decode_revision(bytes: &[u8]) -> u64 {
    let mut buf = [0u8; 8];
    buf.copy_from_slice(bytes);
    u64::from_be_bytes(buf)
}

fn decode_registration<R: Registration>(bytes: &[u8]) -> R {
    serde_json::from_slice(bytes)
        .expect("only RegistryState::register_applied writes what current points at")
}

/// The registry's HTTP surface under `base` (`/peers`, `/proxy-peers`):
/// `POST`/`GET {base}`, `GET {base}/subscribe`, `GET`/`DELETE {base}/{name}`.
pub fn router<R: Registration>(state: RegistryState<R>, base: &str) -> Router {
    let routes = Router::new()
        .route(base, axum::routing::post(register::<R>).get(list::<R>))
        .route(&format!("{base}/subscribe"), get(subscribe::<R>))
        .route(
            &format!("{base}/{{name}}"),
            get(get_one::<R>).delete(delete_one::<R>),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            wayhouse_http::server::BearerAuth::new(state.auth_token.as_deref()),
            wayhouse_http::server::require_bearer,
        ));
    wayhouse_http::protocol::gate(routes, "controller").with_state(state)
}

#[derive(Serialize)]
pub(crate) struct SubmitResponse {
    revision: u64,
    tunnel_address: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    tunnel_network: Option<String>,
    /// Features this controller supports, for a caller that speaks protocol
    /// minor [`CAPABILITIES_SINCE`] or later. Absent for an older caller, which
    /// is the baseline the gating rule promises it (#185). A later change that
    /// adds an optional field lists its name here.
    #[serde(skip_serializing_if = "Option::is_none")]
    capabilities: Option<&'static [&'static str]>,
}

/// The protocol minor that introduced [`SubmitResponse::capabilities`].
const CAPABILITIES_SINCE: u16 = 1;

impl SubmitResponse {
    pub(crate) fn new(
        revision: u64,
        tunnel_address: String,
        tunnel_network: Option<String>,
        caller: &PeerProtocol,
    ) -> Self {
        Self {
            revision,
            tunnel_address,
            tunnel_network,
            capabilities: receiver_supports(caller, CAPABILITIES_SINCE)
                .then_some(&["protocol-gating"]),
        }
    }
}

#[derive(Serialize)]
struct ErrorResponse {
    error: String,
}

fn unprocessable(error: String) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(ErrorResponse { error }),
    )
        .into_response()
}

fn not_registered(noun: &str, name: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(ErrorResponse {
            error: format!("no {noun} registered as {name:?}"),
        }),
    )
        .into_response()
}

/// `POST {base}` — body is one JSON registration. Validated before it ever
/// reaches the store, same posture as `crate::intent::api::submit_intent`.
async fn register<R: Registration>(
    State(state): State<RegistryState<R>>,
    OriginalUri(uri): OriginalUri,
    Extension(caller): Extension<PeerProtocol>,
    headers: axum::http::HeaderMap,
    body: String,
) -> Response {
    let words = wording(R::ROLE);
    let mut reg: R = match wayhouse_http::json::from_body(&body) {
        Ok(reg) => reg,
        Err(e) => return unprocessable(format!("malformed {} registration: {e}", words.noun)),
    };
    if let Err(e) = reg.validate() {
        return unprocessable(e);
    }
    // The `tunnel_registration` kill switch: no NEW names. `POST {base}` is also how a
    // live agent or proxy renews (refreshes `last_seen`) and re-registers after a restart,
    // so a name the registry already knows keeps working with the switch off.
    if !crate::features::on(wayhouse_config::features::TUNNEL_REGISTRATION)
        && !matches!(state.current_for(reg.name()), Ok(Some(_)))
    {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ErrorResponse {
                error: format!(
                    "new {} registrations are switched off (feature tunnel_registration)",
                    words.noun
                ),
            }),
        )
            .into_response();
    }
    if let Some(ha) = &state.ha {
        return ha::register(
            &state,
            ha,
            reg,
            uri.path(),
            body,
            &ForwardHeaders::from_headers(&headers),
            &caller,
        )
        .await;
    }

    let guard = state
        .write_lock
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(holder) = state.pubkey_holder(reg.pubkey(), reg.name()) {
        return claim_error_response(&ClaimError::Rejected(Rejection::PubkeyHeld {
            role: R::ROLE,
            name: holder,
        }));
    }
    let assignment = match state.book.claim(
        R::ROLE,
        reg.name(),
        reg.requested_address(),
        (state.now_fn)(),
    ) {
        Ok(a) => a,
        Err(e) => return claim_error_response(&e),
    };
    // Note: the claim above is kept even if the backends below are rejected
    // (the owner's corrected retry gets the same address, Review Focus 1), and
    // also if storing the registration fails afterwards (a `5xx`; the retry
    // finds the claim idempotent). A stream of distinct names with bad backends
    // can therefore use up the pool; the endpoint is bearer-gated and
    // `DELETE` (or the stale-address warning) is the remedy.
    if let Some(backends) = reg.backends_mut() {
        *backends = match expand_backends(backends, assignment.address) {
            Ok(b) => b,
            Err(e) => {
                return claim_error_response(&ClaimError::Rejected(Rejection::BackendHost(e)))
            }
        };
    }
    reg.set_tunnel_address(assignment.address);

    let registered = state.register_applied(&reg, None);
    drop(guard);
    match registered {
        Ok(Applied::Written(revision)) => {
            tracing::info!(
                revision,
                name = %reg.name(),
                address = %assignment.address,
                "registered a {}",
                words.kind
            );
            (
                StatusCode::OK,
                Json(SubmitResponse::new(
                    revision,
                    assignment.address.to_string(),
                    state.book.network().map(|n| n.to_string()),
                    &caller,
                )),
            )
                .into_response()
        }
        Ok(Applied::AlreadyApplied) => store_error_response(words.log, StoreError::UnexpectedSkip),
        Err(e) => store_error_response(words.log, e),
    }
}

/// `GET {base}` — every name's current registration.
async fn list<R: Registration>(State(state): State<RegistryState<R>>) -> Response {
    match state.all_current() {
        Ok(regs) => Json(regs).into_response(),
        Err(e) => store_error_response(wording(R::ROLE).log, e),
    }
}

/// `GET {base}/{name}` — one name's current registration, `404` if it has
/// never registered.
async fn get_one<R: Registration>(
    State(state): State<RegistryState<R>>,
    Path(name): Path<String>,
) -> Response {
    let words = wording(R::ROLE);
    match state.current_for(&name) {
        Ok(Some(reg)) => Json(reg).into_response(),
        Ok(None) => not_registered(words.noun, &name),
        Err(e) => store_error_response(words.log, e),
    }
}

#[derive(Serialize)]
struct DeleteResponse {
    revision: u64,
    released: Option<String>,
}

/// `DELETE {base}/{name}` — releases the name's tunnel address and tells
/// subscribers (a tombstone) to drop its WireGuard peer. `404` only when the
/// name is unknown everywhere (no current registration *and* no address), so a
/// retry after a crash still completes.
async fn delete_one<R: Registration>(
    State(state): State<RegistryState<R>>,
    OriginalUri(uri): OriginalUri,
    Path(name): Path<String>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Some(ha) = &state.ha {
        return ha::release::<R>(
            ha,
            name,
            uri.path(),
            &ForwardHeaders::from_headers(&headers),
        )
        .await;
    }
    let words = wording(R::ROLE);
    let guard = state
        .write_lock
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let has_current = match state.current.contains_key(name.as_bytes()) {
        Ok(b) => b,
        Err(e) => return store_error_response(words.log, StoreError::from(e)),
    };
    let has_address = match state.book.get(R::ROLE, &name) {
        Ok(a) => a.is_some(),
        Err(e) => return claim_error_response(&e),
    };
    if !has_current && !has_address {
        return not_registered(words.noun, &name);
    }
    let revision = match state.remove_applied(&name, None) {
        Ok(Applied::Written(r)) => r,
        Ok(Applied::AlreadyApplied) => {
            return store_error_response(words.log, StoreError::UnexpectedSkip)
        }
        Err(e) => return store_error_response(words.log, e),
    };
    let released = match state.book.release(R::ROLE, &name) {
        Ok(a) => a,
        Err(e) => return claim_error_response(&e),
    };
    drop(guard);
    tracing::info!(revision, name = %name, address = ?released, "released a {}", words.kind);
    (
        StatusCode::OK,
        Json(DeleteResponse {
            revision,
            released: released.map(|a| a.to_string()),
        }),
    )
        .into_response()
}

#[derive(Deserialize)]
struct SubscribeParams {
    since: Option<u64>,
}

/// `GET {base}/subscribe?since=<revision>` — the exact catch-up-then-tail
/// shape `crate::intent::api::subscribe` uses, applied to this registry's
/// log. Every event is a full registration or a tombstone
/// ([`event_payload`]); a subscriber keeps its own
/// latest-by-name view, exactly like the `current` tree.
async fn subscribe<R: Registration>(
    State(state): State<RegistryState<R>>,
    Query(params): Query<SubscribeParams>,
) -> Response {
    let Ok(permit) = state.subscribers.clone().try_acquire_owned() else {
        tracing::warn!(
            registry = wording(R::ROLE).log,
            max = MAX_SUBSCRIBERS,
            "subscriber cap reached; refusing a stream"
        );
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [(axum::http::header::RETRY_AFTER, "5")],
            Json(serde_json::json!({"error": "too many subscribers; retry shortly"})),
        )
            .into_response();
    };
    let (tx, rx) = mpsc::channel(16);
    let updates = state.updates.subscribe();
    let store = state.store.clone();
    tokio::spawn(
        async move {
            let _permit = permit;
            subscribe_worker(store, updates, params.since.unwrap_or(0), tx).await;
        }
        .instrument(tracing::info_span!(
            "subscribe",
            registry = wording(R::ROLE).log
        )),
    );

    let events = ReceiverStream::new(rx).map(|(revision, bytes)| {
        Ok::<_, Infallible>(Event::default().data(event_payload(revision, &bytes).to_string()))
    });
    Sse::new(events)
        .keep_alive(KeepAlive::default())
        .into_response()
}

pub(crate) async fn subscribe_worker(
    store: Arc<Store>,
    mut updates: broadcast::Receiver<u64>,
    since: u64,
    tx: mpsc::Sender<(u64, RevisionBytes)>,
) {
    let mut last_sent = since;

    if !catch_up(&store, &mut last_sent, &tx).await {
        return;
    }

    loop {
        // An idle subscriber that disconnected ends here too, not at the next revision, so its
        // slot (and worker) does not wait for a write that may never come.
        let received = tokio::select! {
            () = tx.closed() => return,
            r = updates.recv() => r,
        };
        match received {
            Ok(revision) if revision <= last_sent => {}
            // Replay from the cursor rather than fetching just `revision`: a
            // snapshot install wakes once, for its newest revision, and the
            // ones before it must still be sent.
            Ok(_) => {
                if !catch_up(&store, &mut last_sent, &tx).await {
                    return;
                }
            }
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                tracing::warn!(
                    skipped,
                    "registry subscriber lagged; replaying from the store"
                );
                if !catch_up(&store, &mut last_sent, &tx).await {
                    return;
                }
            }
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

async fn catch_up(
    store: &Store,
    last_sent: &mut u64,
    tx: &mpsc::Sender<(u64, RevisionBytes)>,
) -> bool {
    loop {
        let revisions = match store.revisions_page(*last_sent, CATCH_UP_PAGE) {
            Ok(r) => r,
            Err(e) => {
                tracing::error!(error = %e, "store error building the registry catch-up range");
                return false;
            }
        };
        let page_len = revisions.len();
        for (revision, bytes) in revisions {
            if tx.send((revision, bytes)).await.is_err() {
                return false;
            }
            *last_sent = revision;
        }
        if page_len < CATCH_UP_PAGE {
            return true;
        }
    }
}

/// Log payload for a deleted registration. Deliberately not a
/// [`Registration`]: `current` never points at a tombstone, so only
/// subscribers (via [`event_payload`]) ever read one.
pub(crate) fn tombstone_bytes(name: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({ "removed": name }))
        .expect("a json! object always serializes")
}

/// The name a log entry is about: the removed name of a tombstone, else the
/// registration's own.
fn entry_name(bytes: &[u8]) -> Option<String> {
    let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let name = value.get("removed").or_else(|| value.get("name"))?;
    name.as_str().map(str::to_owned)
}

/// The SSE `data:` payload for one log entry:
/// `{"revision":N,"registration":{…}}` for a registration,
/// `{"revision":N,"removed":{"name":"…"}}` for a tombstone.
pub(crate) fn event_payload(revision: u64, bytes: &[u8]) -> serde_json::Value {
    let value: serde_json::Value = serde_json::from_slice(bytes).unwrap_or(serde_json::Value::Null);
    match value.get("removed").and_then(|v| v.as_str()) {
        Some(name) => serde_json::json!({ "revision": revision, "removed": { "name": name } }),
        None => serde_json::json!({ "revision": revision, "registration": value }),
    }
}

// ---- OpenAPI description ----

#[utoipa::path(
    post, path = "/peers", tag = "Tunnel",
    summary = "Register an origin",
    description = "A `wayhouse-agent` registers the origin it fronts: its WireGuard public key, an optional endpoint and the backends it serves. The registration is checked first (a name that is valid for a tunnel, a 32-byte base64 WireGuard \
public key, an `ip:port` endpoint). The controller allocates a tunnel address from `--tunnel-network` (or checks the \
`tunnel_address` the caller asks for) and answers with it; sending the same registration again is how a caller \
refreshes it. A public key can be held by one name only. New names are refused with `503` when the feature flag \
`tunnel_registration` is off. Gated on the `x-wayhouse-protocol` header: an other-major caller gets `426`. A caller on \
protocol 1.1 or later also receives `capabilities`.",
    request_body = crate::peers::PeerRegistration,
    responses(
        (status = 200, description = "Registered.", body = RegisterAnswer),
        (status = 409, description = "The address is held by another owner, the owner already has a different address, or the public key is held by another name.", body = crate::openapi::ErrorBody),
        (status = 422, description = "The registration is malformed or invalid, the address is outside the network or not a host address, or a backend host does not fit.", body = crate::openapi::ErrorBody),
        (status = 426, description = "The caller speaks an incompatible protocol major.", body = crate::openapi::ErrorBody),
        (status = 503, description = "New registrations are switched off, the network is exhausted, or the address book is full.", body = crate::openapi::ErrorBody),
    )
)]
#[allow(dead_code)]
async fn peer_register() {}

#[utoipa::path(
    get, path = "/peers", tag = "Tunnel",
    summary = "List origin registrations",
    description = "Every name's current registration. Gated on the `x-wayhouse-protocol` header.",
    responses(
        (status = 200, description = "The registrations.", body = Vec<crate::peers::PeerRegistration>),
        (status = 426, description = "The caller speaks an incompatible protocol major.", body = crate::openapi::ErrorBody),
    )
)]
#[allow(dead_code)]
async fn peer_list() {}

#[utoipa::path(
    get, path = "/peers/{name}", tag = "Tunnel",
    summary = "Read one registration",
    description = "The current registration of `name`. Gated on the `x-wayhouse-protocol` header.",
    params(("name" = String, Path, description = "The registered name.", example = "game-host-1")),
    responses(
        (status = 200, description = "The registration.", body = crate::peers::PeerRegistration),
        (status = 404, description = "That name never registered.", body = crate::openapi::ErrorBody),
        (status = 426, description = "The caller speaks an incompatible protocol major.", body = crate::openapi::ErrorBody),
    )
)]
#[allow(dead_code)]
async fn peer_get() {}

#[utoipa::path(
    delete, path = "/peers/{name}", tag = "Tunnel",
    summary = "Release a name",
    description = "Releases the name's tunnel address and tells subscribers (with a tombstone) to drop its WireGuard peer. It answers \
`404` only when the name is unknown everywhere, so a retry after a crash still completes. The console's own token may do this too; it also revokes the origin's token and tunnel keys. Gated on the `x-wayhouse-protocol` header.",
    params(("name" = String, Path, description = "The registered name.", example = "game-host-1")),
    responses(
        (status = 200, description = "Released. `released` is the address that was freed, if there was one.", body = ReleaseAnswer),
        (status = 404, description = "The name is unknown.", body = crate::openapi::ErrorBody),
        (status = 426, description = "The caller speaks an incompatible protocol major.", body = crate::openapi::ErrorBody),
    )
)]
#[allow(dead_code)]
async fn peer_release() {}

#[utoipa::path(
    get, path = "/peers/subscribe", tag = "Tunnel",
    summary = "Stream registrations (server-sent events)",
    description = "A long-lived stream in the same catch-up-then-tail shape as `GET /config/subscribe`: every registration log entry after `since`, then each new \
one. An event's data is `{\"revision\": N, \"registration\": {...}}`, or `{\"revision\": N, \"removed\": {\"name\": \"...\"}}` \
for a release. A subscriber keeps its own latest-by-name view. At most 1024 streams are served at once; one more gets `503` with `Retry-After: 5`. Gated on the `x-wayhouse-protocol` header.",
    params(RegistrySubscribeParams),
    responses(
        (status = 200, description = "The event stream.", body = String, content_type = "text/event-stream"),
        (status = 426, description = "The caller speaks an incompatible protocol major.", body = crate::openapi::ErrorBody),
        (status = 503, description = "Too many subscribers.", body = crate::openapi::ErrorBody),
    )
)]
#[allow(dead_code)]
async fn peer_subscribe() {}

#[utoipa::path(
    post, path = "/proxy-peers", tag = "Tunnel",
    summary = "Register a proxy",
    description = "A proxy with a tunnel registers itself so agents can find it: its WireGuard public key and public endpoint. The registration is checked first (a name that is valid for a tunnel, a 32-byte base64 WireGuard \
public key, an `ip:port` endpoint). The controller allocates a tunnel address from `--tunnel-network` (or checks the \
`tunnel_address` the caller asks for) and answers with it; sending the same registration again is how a caller \
refreshes it. A public key can be held by one name only. New names are refused with `503` when the feature flag \
`tunnel_registration` is off. Gated on the `x-wayhouse-protocol` header: an other-major caller gets `426`. A caller on \
protocol 1.1 or later also receives `capabilities`.",
    request_body = crate::proxy_peers::ProxyRegistration,
    responses(
        (status = 200, description = "Registered.", body = RegisterAnswer),
        (status = 409, description = "The address is held by another owner, the owner already has a different address, or the public key is held by another name.", body = crate::openapi::ErrorBody),
        (status = 422, description = "The registration is malformed or invalid, the address is outside the network or not a host address, or a backend host does not fit.", body = crate::openapi::ErrorBody),
        (status = 426, description = "The caller speaks an incompatible protocol major.", body = crate::openapi::ErrorBody),
        (status = 503, description = "New registrations are switched off, the network is exhausted, or the address book is full.", body = crate::openapi::ErrorBody),
    )
)]
#[allow(dead_code)]
async fn proxy_peer_register() {}

#[utoipa::path(
    get, path = "/proxy-peers", tag = "Tunnel",
    summary = "List proxy registrations",
    description = "Every name's current registration. Gated on the `x-wayhouse-protocol` header.",
    responses(
        (status = 200, description = "The registrations.", body = Vec<crate::proxy_peers::ProxyRegistration>),
        (status = 426, description = "The caller speaks an incompatible protocol major.", body = crate::openapi::ErrorBody),
    )
)]
#[allow(dead_code)]
async fn proxy_peer_list() {}

#[utoipa::path(
    get, path = "/proxy-peers/{name}", tag = "Tunnel",
    summary = "Read one registration",
    description = "The current registration of `name`. Gated on the `x-wayhouse-protocol` header.",
    params(("name" = String, Path, description = "The registered name.", example = "edge-1")),
    responses(
        (status = 200, description = "The registration.", body = crate::proxy_peers::ProxyRegistration),
        (status = 404, description = "That name never registered.", body = crate::openapi::ErrorBody),
        (status = 426, description = "The caller speaks an incompatible protocol major.", body = crate::openapi::ErrorBody),
    )
)]
#[allow(dead_code)]
async fn proxy_peer_get() {}

#[utoipa::path(
    delete, path = "/proxy-peers/{name}", tag = "Tunnel",
    summary = "Release a name",
    description = "Releases the name's tunnel address and tells subscribers (with a tombstone) to drop its WireGuard peer. It answers \
`404` only when the name is unknown everywhere, so a retry after a crash still completes. Gated on the `x-wayhouse-protocol` header.",
    params(("name" = String, Path, description = "The registered name.", example = "edge-1")),
    responses(
        (status = 200, description = "Released. `released` is the address that was freed, if there was one.", body = ReleaseAnswer),
        (status = 404, description = "The name is unknown.", body = crate::openapi::ErrorBody),
        (status = 426, description = "The caller speaks an incompatible protocol major.", body = crate::openapi::ErrorBody),
    )
)]
#[allow(dead_code)]
async fn proxy_peer_release() {}

#[utoipa::path(
    get, path = "/proxy-peers/subscribe", tag = "Tunnel",
    summary = "Stream registrations (server-sent events)",
    description = "A long-lived stream in the same catch-up-then-tail shape as `GET /config/subscribe`: every registration log entry after `since`, then each new \
one. An event's data is `{\"revision\": N, \"registration\": {...}}`, or `{\"revision\": N, \"removed\": {\"name\": \"...\"}}` \
for a release. A subscriber keeps its own latest-by-name view. At most 1024 streams are served at once; one more gets `503` with `Retry-After: 5`. Gated on the `x-wayhouse-protocol` header.",
    params(RegistrySubscribeParams),
    responses(
        (status = 200, description = "The event stream.", body = String, content_type = "text/event-stream"),
        (status = 426, description = "The caller speaks an incompatible protocol major.", body = crate::openapi::ErrorBody),
        (status = 503, description = "Too many subscribers.", body = crate::openapi::ErrorBody),
    )
)]
#[allow(dead_code)]
async fn proxy_peer_subscribe() {}

/// What a registration answers.
#[derive(utoipa::ToSchema)]
#[allow(dead_code)] // documentation type: the real type is `registry::SubmitResponse`
struct RegisterAnswer {
    /// The registration's number in the log.
    #[schema(example = 12)]
    revision: u64,
    /// The tunnel address allocated or confirmed.
    #[schema(example = "fd49:89c1:4b5e:60::2")]
    tunnel_address: String,
    /// The network addresses come from, when the controller has one.
    #[schema(example = "fd49:89c1:4b5e:60::/64")]
    tunnel_network: Option<String>,
    /// Features this controller supports; present for a caller on protocol 1.1 or later.
    #[schema(example = json!(["protocol-gating"]))]
    capabilities: Option<Vec<String>>,
}

/// What a release answers.
#[derive(utoipa::ToSchema)]
#[allow(dead_code)] // documentation type: the real type is `registry::DeleteResponse`
struct ReleaseAnswer {
    /// The tombstone's number in the log.
    #[schema(example = 13)]
    revision: u64,
    /// The address that was freed, if the name held one.
    released: Option<String>,
}

#[derive(utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[allow(dead_code)] // documentation type: the real type is `SubscribeParams`
struct RegistrySubscribeParams {
    /// Send only log entries after this revision (default `0`).
    since: Option<u64>,
}

/// The OpenAPI paths of the tunnel registration routes. The routes are generic over the
/// registration type (`router::<R>` serves both `/peers` and `/proxy-peers`), so they are described
/// by the functions above, which are never called.
#[derive(utoipa::OpenApi)]
#[openapi(
    paths(
        peer_register,
        peer_list,
        peer_get,
        peer_release,
        peer_subscribe,
        proxy_peer_register,
        proxy_peer_list,
        proxy_peer_get,
        proxy_peer_release,
        proxy_peer_subscribe
    ),
    components(schemas(crate::peers::PeerRegistration, crate::proxy_peers::ProxyRegistration))
)]
pub(crate) struct RegistriesDoc;

#[allow(clippy::needless_pass_by_value)] // used as a `map_err` callback, which hands the error over by value
fn store_error_response(registry: &str, e: StoreError) -> Response {
    tracing::error!(error = %e, "store error serving the {registry} API");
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
    use crate::peers::PeerRegistration;

    fn reg(name: &str) -> PeerRegistration {
        PeerRegistration {
            name: name.into(),
            pubkey: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into(),
            endpoint: None,
            backends: vec![],
            tunnel_address: Some("10.60.0.1".into()),
            psk_secret: Some(wayhouse_enroll::psk_secret_name(name)),
        }
    }

    fn state() -> (RegistryState<PeerRegistration>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("peers")).unwrap());
        let book = Arc::new(AddressBook::open(&dir.path().join("addresses"), None).unwrap());
        (RegistryState::new(store, None, book), dir)
    }

    fn reg_with_key(name: &str, key_byte: u8) -> PeerRegistration {
        use base64::Engine;
        let mut r = reg(name);
        r.pubkey = base64::engine::general_purpose::STANDARD.encode([key_byte; 32]);
        r
    }

    #[test]
    fn a_pubkey_is_held_by_the_name_that_registered_it() {
        let (state, _dir) = state();
        let a = reg_with_key("a", 1);
        state.register_applied(&a, None).unwrap();
        assert_eq!(state.pubkey_holder(&a.pubkey, "b"), Some("a".into()));
        assert_eq!(state.pubkey_holder(&a.pubkey, "a"), None);
        // A name that moves to a new key frees the old one.
        state.register_applied(&reg_with_key("a", 2), None).unwrap();
        assert_eq!(state.pubkey_holder(&a.pubkey, "b"), None);
        // Deleting the registration frees its key.
        let b = reg_with_key("b", 3);
        state.register_applied(&b, None).unwrap();
        state.remove_applied("b", None).unwrap();
        assert_eq!(state.pubkey_holder(&b.pubkey, "c"), None);
    }

    #[test]
    fn the_pubkey_index_survives_a_reopen_and_a_snapshot_install() {
        let (state, dir) = state();
        let a = reg_with_key("a", 1);
        state.register_applied(&a, None).unwrap();

        let reopened = RegistryState::<PeerRegistration>::new(
            state.store.clone(),
            None,
            Arc::new(AddressBook::open(&dir.path().join("addresses2"), None).unwrap()),
        );
        assert_eq!(reopened.pubkey_holder(&a.pubkey, "b"), Some("a".into()));

        let (fresh, _dir2) = self::state();
        fresh.replace(&state.snapshot().unwrap()).unwrap();
        assert_eq!(fresh.pubkey_holder(&a.pubkey, "b"), Some("a".into()));
    }

    #[test]
    fn names_are_restricted() {
        for ok in ["home", "a.b_c-1", &"x".repeat(64)] {
            assert!(validate_name(ok).is_ok(), "{ok}");
        }
        for bad in ["", " web", "a/b", "a\nb", "subscribe", &"x".repeat(65)] {
            assert!(validate_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn current_is_written_in_the_log_transaction() {
        let (state, _dir) = state();
        let applied = state.register_applied(&reg("home"), Some(7)).unwrap();
        assert_eq!(applied, Applied::Written(1));
        assert_eq!(state.store.applied_index().unwrap(), Some(7));
        assert_eq!(state.current_entry("home").unwrap(), Some((1, reg("home"))));

        // A replay of the same index writes nothing.
        assert_eq!(
            state.register_applied(&reg("home"), Some(7)).unwrap(),
            Applied::AlreadyApplied
        );
        assert_eq!(state.store.current_revision().unwrap(), Some(1));
    }

    #[test]
    fn remove_drops_current_in_the_tombstone_transaction() {
        let (state, _dir) = state();
        state.register_applied(&reg("home"), Some(1)).unwrap();
        assert_eq!(
            state.remove_applied("home", Some(2)).unwrap(),
            Applied::Written(2)
        );
        assert_eq!(state.store.applied_index().unwrap(), Some(2));
        assert_eq!(state.current_for("home").unwrap(), None);
        let tombstone = state.store.get(2).unwrap().unwrap();
        assert_eq!(
            crate::registry::event_payload(2, &tombstone)["removed"]["name"],
            "home"
        );
        assert_eq!(
            state.remove_applied("home", Some(2)).unwrap(),
            Applied::AlreadyApplied
        );
    }

    #[test]
    fn a_write_without_an_index_records_no_applied_index() {
        let (state, _dir) = state();
        assert_eq!(
            state.register_applied(&reg("home"), None).unwrap(),
            Applied::Written(1)
        );
        assert_eq!(
            state.register_applied(&reg("home"), None).unwrap(),
            Applied::Written(2)
        );
        assert_eq!(state.store.applied_index().unwrap(), None);
        assert_eq!(state.current_entry("home").unwrap(), Some((2, reg("home"))));
    }

    #[test]
    fn replace_installs_a_snapshot_with_its_revision_numbers() {
        let (src, _s) = state();
        src.register_applied(&reg("a"), Some(1)).unwrap();
        src.register_applied(&reg("b"), Some(2)).unwrap();
        src.remove_applied("a", Some(3)).unwrap();
        let snapshot = src.snapshot().unwrap();
        assert_eq!(snapshot.current, vec![("b".to_string(), 2)]);
        assert_eq!(snapshot.applied_index, Some(3));

        let (dst, _d) = state();
        dst.register_applied(&reg("stale"), Some(9)).unwrap();
        dst.replace(&snapshot).unwrap();
        assert_eq!(dst.snapshot().unwrap(), snapshot);
        assert_eq!(dst.current_for("stale").unwrap(), None);
        assert_eq!(dst.current_entry("b").unwrap(), Some((2, reg("b"))));
        // The next write continues the log after the installed revisions.
        assert_eq!(
            dst.register_applied(&reg("c"), Some(4)).unwrap(),
            Applied::Written(4)
        );
    }

    fn revision_numbers(state: &RegistryState<PeerRegistration>) -> Vec<u64> {
        state
            .store
            .all_revisions()
            .unwrap()
            .into_iter()
            .map(|(r, _)| r)
            .collect()
    }

    #[test]
    fn compact_keeps_each_names_newest_entry_tombstones_included() {
        let (state, _dir) = state();
        state.register_applied(&reg("a"), Some(1)).unwrap(); // 1
        state.register_applied(&reg("b"), Some(2)).unwrap(); // 2
        state.register_applied(&reg("a"), Some(3)).unwrap(); // 3
        state.remove_applied("b", Some(4)).unwrap(); // 4
        state.register_applied(&reg("c"), Some(5)).unwrap(); // 5
        state.register_applied(&reg("a"), Some(6)).unwrap(); // 6

        assert_eq!(state.compact().unwrap(), 3);
        // `b`'s tombstone stays: a subscriber that still holds `b` and
        // reconnects must learn it is gone.
        assert_eq!(revision_numbers(&state), vec![4, 5, 6]);
        assert_eq!(state.current_entry("a").unwrap(), Some((6, reg("a"))));
        assert_eq!(state.current_for("b").unwrap(), None);
        assert_eq!(state.current_entry("c").unwrap(), Some((5, reg("c"))));
        assert_eq!(state.store.applied_index().unwrap(), Some(6));

        // A cursor taken before the compaction still sees every name that
        // changed after it, at its newest revision.
        let seen: Vec<u64> = state
            .store
            .revisions_after(2)
            .unwrap()
            .into_iter()
            .map(|(r, _)| r)
            .collect();
        assert_eq!(seen, vec![4, 5, 6]);

        // Numbering continues, and a snapshot of the compacted log installs.
        assert_eq!(
            state.register_applied(&reg("d"), Some(7)).unwrap(),
            Applied::Written(7)
        );
        let (dst, _d) = self::state();
        dst.replace(&state.snapshot().unwrap()).unwrap();
        assert_eq!(revision_numbers(&dst), vec![4, 5, 6, 7]);
    }

    #[test]
    fn writes_compact_the_log_every_so_often() {
        let (state, _dir) = state();
        let state = state.with_compact_every(4);
        // The first write after a start compacts too, so a restart never
        // lets a long log sit.
        for i in 1..=8 {
            state.register_applied(&reg("home"), Some(i)).unwrap();
        }
        assert!(revision_numbers(&state).len() <= 4, "the log is bounded");
        assert_eq!(state.current_entry("home").unwrap().unwrap().0, 8);
    }

    #[test]
    fn event_payload_distinguishes_a_registration_from_a_tombstone() {
        let reg = serde_json::to_vec(&reg("home-origin")).unwrap();
        let p = event_payload(3, &reg);
        assert_eq!(p["revision"], 3);
        assert_eq!(p["registration"]["name"], "home-origin");
        assert!(p.get("removed").is_none());

        let p = event_payload(4, &tombstone_bytes("home-origin"));
        assert_eq!(p["revision"], 4);
        assert_eq!(p["removed"]["name"], "home-origin");
        assert!(p.get("registration").is_none());
    }

    #[tokio::test]
    async fn subscribe_worker_replays_every_revision_behind_a_single_wake() {
        // A snapshot install wakes subscribers once, for the newest
        // revision; the ones before it must still reach the subscriber.
        let (state, _d) = state();
        state.register_applied(&reg("a"), None).unwrap();
        let (wake, updates) = broadcast::channel(8);
        let (tx, mut rx) = mpsc::channel(8);
        tokio::spawn(subscribe_worker(state.store.clone(), updates, 0, tx));
        assert_eq!(rx.recv().await.unwrap().0, 1);

        state.register_applied(&reg("b"), None).unwrap();
        state.register_applied(&reg("c"), None).unwrap();
        wake.send(3).unwrap();
        assert_eq!(rx.recv().await.unwrap().0, 2);
        assert_eq!(rx.recv().await.unwrap().0, 3);
    }

    /// E4-controller-api-4: a catch-up longer than one page arrives complete and in order, and
    /// streams past the cap are refused.
    #[tokio::test]
    async fn catch_up_pages_through_a_long_log_and_the_subscriber_cap_holds() {
        let (state, _d) = state();
        let total = CATCH_UP_PAGE + 3;
        for i in 0..total {
            state
                .register_applied(&reg(&format!("n{i}")), None)
                .unwrap();
        }
        let (_wake, updates) = broadcast::channel(8);
        let (tx, mut rx) = mpsc::channel(8);
        tokio::spawn(subscribe_worker(state.store.clone(), updates, 0, tx));
        for want in 1..=total as u64 {
            assert_eq!(rx.recv().await.unwrap().0, want);
        }
        let held: Vec<_> = (0..MAX_SUBSCRIBERS)
            .map(|_| state.subscribers.clone().try_acquire_owned().unwrap())
            .collect();
        assert!(state.subscribers.clone().try_acquire_owned().is_err());
        drop(held);
        assert!(state.subscribers.clone().try_acquire_owned().is_ok());
    }

    /// An idle registry subscriber that disconnects ends its worker at once.
    #[tokio::test]
    async fn an_idle_registry_subscriber_that_disconnects_ends_its_worker() {
        let (state, _d) = state();
        let (_wake, updates) = broadcast::channel(8);
        let (tx, rx) = mpsc::channel(8);
        let worker = tokio::spawn(subscribe_worker(state.store.clone(), updates, 0, tx));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!worker.is_finished());
        drop(rx);
        tokio::time::timeout(std::time::Duration::from_secs(5), worker)
            .await
            .expect("the worker ended without a write")
            .unwrap();
    }
}
