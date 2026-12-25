//! `RaftStateMachine` + `RaftSnapshotBuilder`: applying a committed
//! [`super::WriteRequest`] means calling the index-aware
//! [`crate::api::AppState::apply_entry`] /
//! [`crate::intent::api::IntentState::apply_entry`] — the same writes a
//! direct (non-HA) call makes, plus the Raft log index recorded in the
//! same `kv` transaction so a replayed entry is skipped (crash-idempotent
//! apply) — see `crate::ha`'s module doc. `kv` (via those two
//! `Store`s) is the actual durable content; this module only adds the
//! bookkeeping `openraft` needs on top: last-applied log id, membership,
//! and snapshots.
//!
//! Registry entries (`RegisterOrigin`/`RegisterProxy`, `Release`, `Expire`, `Touch`)
//! apply through [`super::apply_registry`] into the two registries and the
//! shared address book, against the network recorded in
//! [`ClusterState`] by `SetTunnelNetwork` — never the node's own flag.
//!
//! Snapshots are a main path, not a corner case: `openraft` purges the log
//! per [`super::raft_config`]'s snapshot policy, and a follower or learner
//! that lags behind the purge point is caught up by snapshot. A snapshot
//! carries every config, intent and registry revision *at its number* (with
//! the config revision's stage and actor, and each registry's `current`
//! map), the address book, the cluster state and each store's
//! `applied_index`; installing one **replaces** all of them. `get_snapshot_builder` copies
//! that state while serialized with `apply` (the builder then runs in
//! parallel with later applies and never reads live state), and the last
//! built or installed snapshot is persisted in the `raft_snapshot` tree so
//! `get_current_snapshot` can serve it.

use std::sync::Arc;

use crate::kv::transaction::{ConflictableTransactionError, TransactionError};
use openraft::storage::{RaftStateMachine, Snapshot};
use openraft::{
    Entry, EntryPayload, LogId, RaftSnapshotBuilder, SnapshotMeta, StorageError, StorageIOError,
    StoredMembership,
};
use serde::{Deserialize, Serialize};

use super::apply_registry;
use super::cluster_state::{ClusterSnapshot, ClusterState};
use super::import;
use super::{NodeId, PluginReject, TypeConfig, WriteRequest, WriteResponse};
use crate::addresses::{AddressBook, BookSnapshot, Network, Rejection, Role};
use crate::api::{AppState, Stage};
use crate::intent::api::IntentState;
use crate::peers::api::PeersState;
use crate::plugins::{Applied, PluginOp, PluginSnapshot, PluginStore};
use crate::proxy_peers::api::ProxyPeersState;
use crate::registry::RegistrySnapshot;
use crate::store::SiblingWrite;

const SM_META_KEY: &[u8] = b"sm_meta";
/// Log index below which every config entry is scrubbed ([`AppState::purge_secrets`]).
const LOG_SCRUB_MARK_KEY: &[u8] = b"log_scrub_mark";
/// Keys of the `raft_snapshot` tree: the current snapshot's
/// [`SnapshotMeta`] (JSON) and its serialized [`SnapshotContent`].
const SNAPSHOT_META_KEY: &[u8] = b"meta";
const SNAPSHOT_DATA_KEY: &[u8] = b"data";

type Membership = StoredMembership<NodeId, openraft::BasicNode>;

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct SmMeta {
    last_applied_log: Option<LogId<NodeId>>,
    last_membership: Membership,
}

/// One config revision in a snapshot, with the metadata stored beside it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RevisionSnap {
    pub revision: u64,
    pub bytes: Vec<u8>,
    pub stage: Stage,
    pub actor: Option<String>,
}

/// The full snapshot content: every revision of every log at its number,
/// the registries' `current` maps, the address book, the cluster state and
/// each store's `applied_index` — enough to replace every database the
/// state machine drives exactly. Every section is required: a snapshot
/// persisted before the registries were replicated (before 2026-10-03)
/// lacks some and is rejected on install, never read as empty
/// ([`decode_snapshot`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SnapshotContent {
    pub config: Vec<RevisionSnap>,
    pub intent: Vec<(u64, Vec<u8>)>,
    pub config_applied: Option<u64>,
    /// The config revision on trial, if any (`crate::confirm`).
    #[serde(default)]
    pub config_pending: Option<crate::confirm::Pending>,
    pub intent_applied: Option<u64>,
    /// Each log's upward relay cursor (`slave` tiers; `0` otherwise).
    pub config_relay_cursor: u64,
    pub intent_relay_cursor: u64,
    pub peers: RegistrySnapshot,
    pub proxy_peers: RegistrySnapshot,
    pub book: BookSnapshot,
    pub cluster: ClusterSnapshot,
    /// Plugin installs and state (not module blobs). A snapshot from a build
    /// without plugins has none, which installs as no plugins.
    #[serde(default)]
    pub plugins: PluginSnapshot,
    /// ACME sites, account, certificates (keys sealed) and retry state.
    #[serde(default)]
    pub acme: crate::acme::AcmeSnapshot,
    /// UI records (dashboards, themes, filters, layout, defaults).
    #[serde(default)]
    pub ui: crate::ui_data::UiSnapshot,
}

/// Parses a received snapshot. One in an older format (a section missing)
/// is an error naming that, so a follower never installs it as empty
/// registries and an empty address book.
fn decode_snapshot(bytes: &[u8]) -> Result<SnapshotContent, std::io::Error> {
    serde_json::from_slice(bytes).map_err(|e| {
        std::io::Error::other(format!(
            "the snapshot format is not this build's (a snapshot written before \
             2026-10-03 is not supported; start this node from empty storage): {e}"
        ))
    })
}

/// The registries and the shared address book the state machine applies
/// registry entries into.
pub struct Registries {
    pub peers: Arc<PeersState>,
    pub proxy_peers: Arc<ProxyPeersState>,
    pub book: Arc<AddressBook>,
}

/// An owned copy of everything a snapshot holds, taken by
/// `get_snapshot_builder` on the state-machine worker (serialized with
/// `apply`), so building it later never reads live state.
pub struct SnapshotCopy {
    content: SnapshotContent,
    meta: SmMeta,
}

/// `openraft`'s snapshot builder: serializes its [`SnapshotCopy`] and
/// persists the result as the current snapshot. `copy` is the error when
/// taking the copy failed (`get_snapshot_builder` cannot return one);
/// `build_snapshot` reports it.
pub struct SnapshotBuilder {
    copy: Result<SnapshotCopy, StorageError<NodeId>>,
    snapshots: crate::kv::Tree,
    /// Scrubs the persisted snapshot once it is saved: the copy was taken before a later apply
    /// may have retired a revision it still holds in plaintext.
    state: Arc<StateMachineStore>,
}

pub struct StateMachineStore {
    config: Arc<AppState>,
    intent: Arc<IntentState>,
    peers: Arc<PeersState>,
    proxy_peers: Arc<ProxyPeersState>,
    book: Arc<AddressBook>,
    /// The replicated network registry entries are applied against.
    cluster: Arc<ClusterState>,
    /// Replicated plugin installs and state, applied on every replica.
    plugins: PluginStore,
    /// Replicated ACME state, applied on every replica.
    acme: crate::acme::AcmeStore,
    /// Replicated UI records, applied on every replica.
    ui: crate::ui_data::UiStore,
    /// `Some((node id, data dir))` to warn about unimported pre-HA data.
    pre_ha_notice: Option<(NodeId, std::path::PathBuf)>,
    meta: crate::kv::Tree,
    /// The last built or installed snapshot (`meta`, `data`).
    snapshots: crate::kv::Tree,
    /// The Raft log's entries (`ha::log_store`), whose retired configs are scrubbed in place.
    log: crate::kv::Tree,
    /// What the saved snapshot's scrub pass already found clean, so a pass reads only what is new.
    clean: CleanRevisions,
}

/// Revisions of the saved snapshot a scrub pass found free of plaintext secrets, by number and a
/// keyed hash of their text (keyed per process, so no config can be crafted to collide). A pass
/// runs after every config apply; without this it re-parses every stored revision each time, a
/// cost that grows with the history and reached seconds per write on a loaded host. Text that
/// changed under the same number hashes differently and is looked at again.
#[derive(Default)]
struct CleanRevisions {
    hasher: std::collections::hash_map::RandomState,
    seen: std::sync::Mutex<std::collections::HashMap<u64, u64>>,
}

impl CleanRevisions {
    fn hash(&self, bytes: &[u8]) -> u64 {
        use std::hash::BuildHasher;
        self.hasher.hash_one(bytes)
    }

    fn knows(&self, revision: u64, bytes: &[u8]) -> bool {
        let seen = self
            .seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        seen.get(&revision) == Some(&self.hash(bytes))
    }

    fn remember(&self, revision: u64, bytes: &[u8]) {
        let mut seen = self
            .seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        seen.insert(revision, self.hash(bytes));
    }
}

/// The audit line of a plugin secret change: install, slot, key id and actor, never the
/// value (the entry holds ciphertext only).
fn audit(what: &str, install: &str, slot: &str, key_id: Option<&str>, actor: Option<&str>) {
    tracing::info!(
        target: "wayhouse_controller::plugins::audit",
        what, install, slot, key_id, actor,
        "plugin secret changed"
    );
}

impl StateMachineStore {
    pub fn open(
        db: &crate::kv::Db,
        config: Arc<AppState>,
        intent: Arc<IntentState>,
        registries: Registries,
    ) -> Result<Self, crate::kv::Error> {
        let state = StateMachineStore {
            config,
            intent,
            peers: registries.peers,
            proxy_peers: registries.proxy_peers,
            book: registries.book,
            cluster: Arc::new(ClusterState::open(db)?),
            plugins: PluginStore::open(db)?,
            acme: crate::acme::AcmeStore::open(db)?,
            ui: crate::ui_data::UiStore::open(db)?,
            pre_ha_notice: None,
            meta: db.open_tree("raft_sm_meta")?,
            snapshots: db.open_tree("raft_snapshot")?,
            log: db.open_tree("raft_log")?,
            clean: CleanRevisions::default(),
        };
        // The one-time scrub of a store written before #474, and a catch-up after a crash that
        // fell between a revision's scrub and its log entry's. Idempotent, so it runs every start.
        state.config.redact_retired();
        state.purge_secrets();
        Ok(state)
    }

    /// The Raft log index below which every config entry is already scrubbed (0 when unknown).
    fn log_scrub_mark(&self) -> u64 {
        self.meta
            .get(LOG_SCRUB_MARK_KEY)
            .ok()
            .flatten()
            .and_then(|v| <[u8; 8]>::try_from(v.as_ref()).ok())
            .map_or(0, u64::from_be_bytes)
    }

    /// Only ever raised, and a failed write only means the next pass reads more.
    fn set_log_scrub_mark(&self, next: u64) {
        if next > self.log_scrub_mark() {
            if let Err(e) = self
                .meta
                .insert(LOG_SCRUB_MARK_KEY, next.to_be_bytes().as_slice())
            {
                tracing::warn!(error = %e, "saving the log scrub mark failed; the next pass rescans");
            }
        }
    }

    /// Scrubs the plaintext secrets out of every retained copy of a retired config revision that
    /// this node holds outside the config store: the already-applied entries of the Raft log
    /// and the persisted snapshot. What stays whole is exactly what the config store keeps
    /// whole ([`AppState::kept_bytes`]), so a revision is never scrubbed in one place while it
    /// is still live in another. Errors are logged: the next config write, or the next start, tries again.
    /// `true` when both ran.
    pub fn purge_secrets(&self) -> bool {
        let mut ok = true;
        // The applied index first, the kept set second. `build_snapshot` runs this beside the
        // apply loop: read the other way round, an apply landing in between would put its entry
        // under the index while the kept set still names the older live revision, and the live
        // revision's entry would be scrubbed. Read in this order the kept set is never older
        // than the index, so everything under the index is judged against the state that covers it.
        let applied = match self.read_meta() {
            Ok(meta) => meta.last_applied_log.map(|l| l.index),
            Err(e) => {
                ok = false;
                tracing::error!(error = %e, "reading the applied index failed; log not scrubbed");
                None
            }
        };
        let kept = match self.config.kept_bytes() {
            Ok(kept) => kept,
            Err(e) => {
                tracing::error!(error = %e, "reading the kept config revisions failed; log and snapshot not scrubbed");
                return false;
            }
        };
        let mut scrubbed = 0;
        // Nothing applied yet means no applied entry to scrub.
        if let Some(applied) = applied {
            // The log below the saved mark is already scrubbed: a pass reads only what is new.
            let from = self.log_scrub_mark();
            match super::log_store::redact_applied(&self.log, from, applied, &kept) {
                Ok((n, next)) => {
                    scrubbed += n;
                    self.set_log_scrub_mark(next);
                }
                Err(e) => {
                    ok = false;
                    tracing::error!(error = %e, "scrubbing the raft log failed");
                }
            }
        }
        match redact_snapshot(
            &self.snapshots,
            &kept,
            &self.clean,
            &wayhouse_config::redact_secrets,
        ) {
            Ok(n) => scrubbed += n,
            Err(e) => {
                ok = false;
                tracing::error!(error = %e, "scrubbing the persisted snapshot failed");
            }
        }
        if scrubbed > 0 {
            tracing::info!(
                copies = scrubbed,
                "redacted secrets in retired revisions' raft log entries and snapshot"
            );
        }
        ok
    }

    /// Makes an applied `Import` warn on a node that set its own pre-HA data
    /// aside but was not the source: that data stays untouched.
    pub fn with_pre_ha_notice(mut self, node_id: NodeId, data_dir: std::path::PathBuf) -> Self {
        self.pre_ha_notice = Some((node_id, data_dir));
        self
    }

    fn warn_if_unimported(&self, content: &import::ImportContent) {
        let Some((node_id, data_dir)) = &self.pre_ha_notice else {
            return;
        };
        if *node_id == content.source {
            return;
        }
        for name in ["peers", "proxy-peers", "tunnel-addresses"] {
            let dir = data_dir.join(format!("{name}.pre-ha"));
            if dir.exists() {
                tracing::warn!(
                    dir = %dir.display(),
                    source = content.source,
                    "the cluster imported node {}'s pre-HA registrations; this node's own \
                     pre-HA data is left untouched and was not imported",
                    content.source
                );
            }
        }
    }

    /// The replicated plugin installs and state.
    pub fn plugins(&self) -> &PluginStore {
        &self.plugins
    }

    /// The replicated ACME state.
    pub fn acme(&self) -> &crate::acme::AcmeStore {
        &self.acme
    }

    /// The replicated UI records.
    pub fn ui(&self) -> &crate::ui_data::UiStore {
        &self.ui
    }

    /// The replicated cluster state (the recorded tunnel network).
    pub fn cluster(&self) -> &Arc<ClusterState> {
        &self.cluster
    }

    // `StorageError` is `openraft`'s own type, sized by its own variants —
    // not something a caller in this crate can shrink.
    #[allow(clippy::result_large_err)]
    fn read_meta(&self) -> Result<SmMeta, StorageError<NodeId>> {
        Ok(self
            .meta
            .get(SM_META_KEY)
            .map_err(|e| StorageIOError::read(&e))?
            .map(|v| serde_json::from_slice(&v))
            .transpose()
            .map_err(|e| StorageIOError::read(&e))?
            .unwrap_or_default())
    }

    #[allow(clippy::result_large_err)] // same as `read_meta` above
    fn write_meta(&self, meta: &SmMeta) -> Result<(), StorageError<NodeId>> {
        let bytes = serde_json::to_vec(meta).map_err(|e| StorageIOError::write(&e))?;
        self.meta
            .insert(SM_META_KEY, bytes)
            .map_err(|e| StorageIOError::write(&e))?;
        self.meta.flush().map_err(|e| StorageIOError::write(&e))?;
        Ok(())
    }

    /// Copies every store (revisions, stage, actor, registries' `current`,
    /// the address book, the cluster state, each `applied_index`) and the
    /// HA meta. Runs on the state-machine worker, so no apply interleaves.
    #[allow(clippy::result_large_err)] // same as `read_meta` above
    fn copy(&self) -> Result<SnapshotCopy, StorageError<NodeId>> {
        let config_store = &self.config.store;
        let mut config = Vec::new();
        for (revision, bytes) in config_store
            .all_revisions()
            .map_err(|e| StorageIOError::read_state_machine(&e))?
        {
            let key = revision.to_be_bytes();
            let stage = match self
                .config
                .stage
                .get(key)
                .map_err(|e| StorageIOError::read_state_machine(&e))?
            {
                Some(v) => serde_json::from_slice(&v)
                    .map_err(|e| StorageIOError::read_state_machine(&e))?,
                None => Stage::promoted(),
            };
            let actor = self
                .config
                .actors
                .get(key)
                .map_err(|e| StorageIOError::read_state_machine(&e))?
                .map(|v| String::from_utf8_lossy(&v).into_owned());
            config.push(RevisionSnap {
                revision,
                bytes,
                stage,
                actor,
            });
        }
        let intent_store = &self.intent.store;
        Ok(SnapshotCopy {
            content: SnapshotContent {
                config,
                intent: intent_store
                    .all_revisions()
                    .map_err(|e| StorageIOError::read_state_machine(&e))?,
                config_applied: config_store
                    .applied_index()
                    .map_err(|e| StorageIOError::read_state_machine(&e))?,
                config_pending: self
                    .config
                    .pending()
                    .map_err(|e| StorageIOError::read_state_machine(&e))?,
                intent_applied: intent_store
                    .applied_index()
                    .map_err(|e| StorageIOError::read_state_machine(&e))?,
                config_relay_cursor: self
                    .config
                    .relay
                    .get()
                    .map_err(|e| StorageIOError::read_state_machine(&e))?,
                intent_relay_cursor: self
                    .intent
                    .relay
                    .get()
                    .map_err(|e| StorageIOError::read_state_machine(&e))?,
                peers: self
                    .peers
                    .snapshot()
                    .map_err(|e| StorageIOError::read_state_machine(&e))?,
                proxy_peers: self
                    .proxy_peers
                    .snapshot()
                    .map_err(|e| StorageIOError::read_state_machine(&e))?,
                book: self
                    .book
                    .snapshot()
                    .map_err(|e| StorageIOError::read_state_machine(&e))?,
                cluster: self
                    .cluster
                    .snapshot()
                    .map_err(|e| StorageIOError::read_state_machine(&e))?,
                plugins: self
                    .plugins
                    .snapshot()
                    .map_err(|e| StorageIOError::read_state_machine(&e))?,
                acme: self
                    .acme
                    .snapshot()
                    .map_err(|e| StorageIOError::read_state_machine(&e))?,
                ui: self
                    .ui
                    .snapshot()
                    .map_err(|e| StorageIOError::read_state_machine(&e))?,
            },
            meta: self.read_meta()?,
        })
    }

    /// A plugin entry at `index`. A refusal is a normal response, never a storage
    /// error, so one bad entry cannot wedge the state machine; a replay answers
    /// `Revision(None)` like the other stores' (nobody awaits it).
    #[allow(clippy::result_large_err)] // same as `read_meta` above
    fn apply_plugin(
        &self,
        index: u64,
        op: PluginOp<'_>,
    ) -> Result<WriteResponse, StorageError<NodeId>> {
        let applied = self
            .plugins
            .apply_at(index, op)
            .map_err(|e| StorageIOError::write_state_machine(&e))?;
        Ok(match applied {
            Applied::Replayed => WriteResponse::Revision(None),
            Applied::Done(revision) => WriteResponse::PluginApplied(revision),
            Applied::Exists => WriteResponse::PluginRejected(PluginReject::Exists),
            Applied::NoSuchInstall => WriteResponse::PluginRejected(PluginReject::NoSuchInstall),
            Applied::Stale => WriteResponse::PluginRejected(PluginReject::Stale),
            Applied::WrongTerm => WriteResponse::PluginRejected(PluginReject::WrongTerm),
            Applied::Invalid(why) => {
                tracing::warn!(index, %why, "refused a malformed plugin entry");
                WriteResponse::PluginRejected(PluginReject::Invalid)
            }
            Applied::Rewrapped(skipped) => WriteResponse::PluginRewrapped(skipped),
        })
    }

    /// `SetTunnelNetwork` at `index`: records the cluster's network once.
    /// An unparsable network is a deterministic rejection (every replica
    /// parses the same string), never a storage error.
    #[allow(clippy::result_large_err)] // same as `read_meta` above
    #[allow(clippy::needless_pass_by_value)] // owned like the other state-machine writes
    fn set_tunnel_network(
        &self,
        network: Option<String>,
        index: u64,
    ) -> Result<WriteResponse, StorageError<NodeId>> {
        let parsed = match network.as_deref().map(Network::parse).transpose() {
            Ok(parsed) => parsed,
            Err(e) => return Ok(WriteResponse::Rejected(Rejection::InvalidNetwork(e))),
        };
        self.cluster
            .record(parsed, index)
            .map_err(|e| StorageIOError::write_state_machine(&e))?;
        Ok(WriteResponse::Recorded)
    }

    /// Replaces the config store (with its stage and actor trees), the
    /// intent store, both registries, the address book and the cluster
    /// state by `content`, one transaction per database.
    #[allow(clippy::result_large_err)] // same as `read_meta` above
    fn replace_stores(&self, content: &SnapshotContent) -> Result<(), StorageError<NodeId>> {
        let config = &self.config;
        let revisions: Vec<_> = content
            .config
            .iter()
            .map(|r| (r.revision, r.bytes.clone()))
            .collect();
        let mut siblings = Vec::new();
        for r in &content.config {
            let key = r.revision.to_be_bytes().to_vec();
            siblings.push(SiblingWrite {
                tree: &config.stage,
                key: key.clone(),
                value: Some(
                    serde_json::to_vec(&r.stage)
                        .map_err(|e| StorageIOError::write_state_machine(&e))?,
                ),
            });
            if let Some(actor) = &r.actor {
                siblings.push(SiblingWrite {
                    tree: &config.actors,
                    key,
                    value: Some(actor.as_bytes().to_vec()),
                });
            }
        }
        siblings.push(config.relay.write(content.config_relay_cursor));
        if let Some(pending) = &content.config_pending {
            siblings.push(SiblingWrite {
                tree: &config.pending,
                key: crate::confirm::PENDING_KEY.to_vec(),
                value: Some(serde_json::to_vec(pending).expect("Pending always serializes")),
            });
        }
        config
            .store
            .replace_all_with(
                &revisions,
                content.config_applied,
                &[
                    &config.stage,
                    &config.actors,
                    &config.pending,
                    config.relay.tree(),
                ],
                siblings,
            )
            .map_err(|e| StorageIOError::write_state_machine(&e))?;
        self.intent
            .store
            .replace_all_with(
                &content.intent,
                content.intent_applied,
                &[self.intent.relay.tree()],
                vec![self.intent.relay.write(content.intent_relay_cursor)],
            )
            .map_err(|e| StorageIOError::write_state_machine(&e))?;
        self.peers
            .replace(&content.peers)
            .map_err(|e| StorageIOError::write_state_machine(&e))?;
        self.proxy_peers
            .replace(&content.proxy_peers)
            .map_err(|e| StorageIOError::write_state_machine(&e))?;
        self.book
            .replace(&content.book)
            .map_err(|e| StorageIOError::write_state_machine(&e))?;
        self.cluster
            .replace(&content.cluster)
            .map_err(|e| StorageIOError::write_state_machine(&e))?;
        self.plugins
            .replace(&content.plugins)
            .map_err(|e| StorageIOError::write_state_machine(&e))?;
        self.acme
            .replace(&content.acme)
            .map_err(|e| StorageIOError::write_state_machine(&e))?;
        self.ui
            .replace(&content.ui)
            .map_err(|e| StorageIOError::write_state_machine(&e))?;

        // Wake live subscribers so they re-read from the replaced store.
        if let Some(r) = content.config.last() {
            let _ = config.updates.send(r.revision);
        }
        if let Some((r, _)) = content.intent.last() {
            let _ = self.intent.updates.send(*r);
        }
        Ok(())
    }
}

/// Scrubs the retired revisions out of the persisted snapshot's content, in place: its `meta` is
/// unchanged and the new `data` is written only if the stored one is still the one that was read.
/// A revision whose bytes are one of `kept` stays whole. Returns how many revisions it scrubbed.
fn redact_snapshot(
    tree: &crate::kv::Tree,
    kept: &[Vec<u8>],
    clean: &CleanRevisions,
    scrub: &dyn Fn(&str) -> Option<String>,
) -> Result<usize, String> {
    let Some(data) = tree.get(SNAPSHOT_DATA_KEY).map_err(|e| e.to_string())? else {
        return Ok(0);
    };
    let mut content: SnapshotContent = match serde_json::from_slice(&data) {
        Ok(content) => content,
        // A snapshot an older build wrote and this one cannot read is also one it never sends.
        Err(_) => return Ok(0),
    };
    let mut scrubbed = 0;
    for r in &mut content.config {
        if kept.contains(&r.bytes) || clean.knows(r.revision, &r.bytes) {
            continue;
        }
        let Some(text) = std::str::from_utf8(&r.bytes).ok() else {
            continue;
        };
        if let Some(new) = scrub(text) {
            r.bytes = new.into_bytes();
            scrubbed += 1;
        }
        // Scrubbed, or `scrub` had nothing to do with it (clean, or text it cannot read): a
        // rerun on this exact text gives the same answer, so it is not asked again.
        clean.remember(r.revision, &r.bytes);
    }
    if scrubbed == 0 {
        return Ok(0);
    }
    let new = serde_json::to_vec(&content).map_err(|e| e.to_string())?;
    let written = tree
        .transaction::<_, _, std::convert::Infallible>(|t| {
            if t.get(SNAPSHOT_DATA_KEY)?
                .is_some_and(|now| now.as_ref() == &*data)
            {
                t.insert(SNAPSHOT_DATA_KEY, new.as_slice())?;
                return Ok(true);
            }
            Ok(false)
        })
        .map_err(|e| match e {
            TransactionError::Storage(e) => e.to_string(),
            TransactionError::Abort(never) => match never {},
        })?;
    if written {
        tree.flush().map_err(|e| e.to_string())?;
        Ok(scrubbed)
    } else {
        // A newer snapshot landed meanwhile: it was built from the live stores, so look again.
        redact_snapshot(tree, kept, clean, scrub)
    }
}

/// Persists `meta` + `data` as the current snapshot, in one transaction,
/// unless the stored one already reaches as far (`last_log_id` >= the new
/// one's). `build_snapshot` runs in a task of its own, concurrently with
/// `install_snapshot`, so a build taken before an install can finish after
/// it; the stored snapshot must never go backwards behind the purge point.
#[allow(clippy::result_large_err)] // `StorageError` is openraft's, see `read_meta`
fn save_snapshot(
    tree: &crate::kv::Tree,
    meta: &SnapshotMeta<NodeId, openraft::BasicNode>,
    data: &[u8],
) -> Result<(), StorageError<NodeId>> {
    let sig = || Some(meta.signature());
    let meta_bytes =
        serde_json::to_vec(meta).map_err(|e| StorageIOError::write_snapshot(sig(), &e))?;
    let outcome = tree.transaction(|t| {
        if let Some(stored) = t.get(SNAPSHOT_META_KEY)? {
            let stored: SnapshotMeta<NodeId, openraft::BasicNode> =
                serde_json::from_slice(&stored).map_err(ConflictableTransactionError::Abort)?;
            if stored.last_log_id >= meta.last_log_id {
                return Ok(false);
            }
        }
        t.insert(SNAPSHOT_META_KEY, meta_bytes.as_slice())?;
        t.insert(SNAPSHOT_DATA_KEY, data)?;
        Ok(true)
    });
    let written = outcome.map_err(|e| match e {
        TransactionError::Storage(e) => StorageIOError::write_snapshot(sig(), &e),
        TransactionError::Abort(e) => StorageIOError::write_snapshot(sig(), &e),
    })?;
    if written {
        tree.flush()
            .map_err(|e| StorageIOError::write_snapshot(sig(), &e))?;
    }
    Ok(())
}

impl RaftSnapshotBuilder<TypeConfig> for SnapshotBuilder {
    async fn build_snapshot(&mut self) -> Result<Snapshot<TypeConfig>, StorageError<NodeId>> {
        // Only serializes the copy `get_snapshot_builder` took: `openraft`
        // runs this in parallel with later applies, so the live stores may
        // already be ahead of `self.copy.meta`.
        let copy = self.copy.as_ref().map_err(Clone::clone)?;
        let data = serde_json::to_vec(&copy.content)
            .map_err(|e| StorageIOError::read_state_machine(&e))?;
        let meta = &copy.meta;
        let snapshot_id = match &meta.last_applied_log {
            Some(id) => format!("{}-{}", id.leader_id, id.index),
            None => "empty".to_string(),
        };
        let snapshot_meta = SnapshotMeta {
            last_log_id: meta.last_applied_log,
            last_membership: meta.last_membership.clone(),
            snapshot_id,
        };
        save_snapshot(&self.snapshots, &snapshot_meta, &data)?;
        // The copy this was built from may predate a retiring apply.
        self.state.purge_secrets();

        Ok(Snapshot {
            meta: snapshot_meta,
            snapshot: Box::new(std::io::Cursor::new(data)),
        })
    }
}

impl RaftStateMachine<TypeConfig> for Arc<StateMachineStore> {
    type SnapshotBuilder = SnapshotBuilder;

    async fn applied_state(
        &mut self,
    ) -> Result<
        (
            Option<LogId<NodeId>>,
            StoredMembership<NodeId, openraft::BasicNode>,
        ),
        StorageError<NodeId>,
    > {
        let meta = self.read_meta()?;
        Ok((meta.last_applied_log, meta.last_membership))
    }

    async fn apply<I>(&mut self, entries: I) -> Result<Vec<WriteResponse>, StorageError<NodeId>>
    where
        I: IntoIterator<Item = Entry<TypeConfig>> + Send,
        I::IntoIter: Send,
    {
        let mut meta = self.read_meta()?;
        let mut out = Vec::new();
        // Whether a config revision may have retired in this batch (the stores scrub themselves
        // as they apply; the Raft log and the saved snapshot are scrubbed once, after).
        let mut config_changed = false;

        for entry in entries {
            meta.last_applied_log = Some(entry.log_id);

            let index = entry.log_id.index;
            let entry_term = entry.log_id.leader_id.term;
            let response = match entry.payload {
                EntryPayload::Blank => WriteResponse::Revision(None),
                EntryPayload::Normal(req) => {
                    config_changed |= matches!(
                        req,
                        WriteRequest::Config { .. }
                            | WriteRequest::RelayConfig { .. }
                            | WriteRequest::ConfirmConfig { .. }
                            | WriteRequest::RevertConfig { .. }
                            | WriteRequest::Promote(_)
                            | WriteRequest::PromoteTrial { .. }
                    );
                    // Each step is skipped when its database already
                    // absorbed `index` — openraft re-delivers entries
                    // after a crash that lost `last_applied_log`, and the
                    // `applied_index` lives in the same `kv` transaction
                    // as the revision so a replay writes nothing. A skipped
                    // step has no new revision to report; nobody awaits the
                    // response of a replayed entry.
                    match req {
                        WriteRequest::Config {
                            bytes,
                            stage,
                            actor,
                            trial,
                        } => WriteResponse::Revision(
                            self.config
                                .apply_entry(index, bytes, stage, actor.as_deref(), trial.as_ref())
                                .map_err(|e| StorageIOError::write_state_machine(&e))?,
                        ),
                        WriteRequest::Intent(bytes) => WriteResponse::Revision(
                            self.intent
                                .apply_entry(index, bytes)
                                .map_err(|e| StorageIOError::write_state_machine(&e))?,
                        ),
                        WriteRequest::RelayConfig {
                            bytes,
                            parent_revision,
                        } => WriteResponse::Revision(
                            self.config
                                .apply_relayed_entry(index, bytes, parent_revision)
                                .map_err(|e| StorageIOError::write_state_machine(&e))?,
                        ),
                        WriteRequest::RelayIntent {
                            bytes,
                            parent_revision,
                        } => WriteResponse::Revision(
                            self.intent
                                .apply_relayed_entry(index, bytes, parent_revision)
                                .map_err(|e| StorageIOError::write_state_machine(&e))?,
                        ),
                        WriteRequest::ConfirmConfig { revision } => WriteResponse::Revision(
                            self.config
                                .confirm_entry(index, revision)
                                .map_err(|e| StorageIOError::write_state_machine(&e))?
                                .then_some(revision),
                        ),
                        WriteRequest::RevertConfig { revision, actor } => WriteResponse::Revision(
                            self.config
                                .revert_entry(index, revision, actor.as_deref())
                                .map_err(|e| StorageIOError::write_state_machine(&e))?,
                        ),
                        WriteRequest::Promote(revision) => {
                            // A promote of a revision this replica doesn't
                            // have (shouldn't happen — the promoted
                            // revision was itself a committed, and
                            // therefore already-applied, entry) is a
                            // no-op that still advances the index; the
                            // direct (non-HA) `promote_revision` call is
                            // what gives an accurate `404` to the caller.
                            self.config
                                .promote_entry(index, revision, None)
                                .map_err(|e| StorageIOError::write_state_machine(&e))?;
                            WriteResponse::Revision(Some(revision))
                        }
                        WriteRequest::PromoteTrial { revision, trial } => {
                            self.config
                                .promote_entry(index, revision, Some(&trial))
                                .map_err(|e| StorageIOError::write_state_machine(&e))?;
                            WriteResponse::Revision(Some(revision))
                        }
                        // Registry entries read nothing node-local: `now`
                        // comes from the entry, the network from the
                        // replicated `ClusterState`.
                        WriteRequest::RegisterOrigin { reg, now } => apply_registry::register(
                            &self.peers,
                            &self.book,
                            &self.cluster,
                            reg,
                            now,
                            index,
                        )?,
                        WriteRequest::RegisterProxy { reg, now } => apply_registry::register(
                            &self.proxy_peers,
                            &self.book,
                            &self.cluster,
                            reg,
                            now,
                            index,
                        )?,
                        WriteRequest::Release {
                            role: Role::Origin,
                            name,
                        } => apply_registry::release(
                            &self.peers,
                            &self.book,
                            &self.cluster,
                            &name,
                            index,
                        )?,
                        WriteRequest::Release {
                            role: Role::Proxy,
                            name,
                        } => apply_registry::release(
                            &self.proxy_peers,
                            &self.book,
                            &self.cluster,
                            &name,
                            index,
                        )?,
                        WriteRequest::Expire {
                            role: Role::Origin,
                            name,
                            last_seen_before,
                        } => apply_registry::expire(
                            &self.peers,
                            &self.book,
                            &self.cluster,
                            &name,
                            last_seen_before,
                            index,
                        )?,
                        WriteRequest::Expire {
                            role: Role::Proxy,
                            name,
                            last_seen_before,
                        } => apply_registry::expire(
                            &self.proxy_peers,
                            &self.book,
                            &self.cluster,
                            &name,
                            last_seen_before,
                            index,
                        )?,
                        WriteRequest::Touch {
                            role: Role::Origin,
                            name,
                            now,
                        } => apply_registry::touch(
                            &self.peers,
                            &self.book,
                            &self.cluster,
                            &name,
                            now,
                            index,
                        )?,
                        WriteRequest::Touch {
                            role: Role::Proxy,
                            name,
                            now,
                        } => apply_registry::touch(
                            &self.proxy_peers,
                            &self.book,
                            &self.cluster,
                            &name,
                            now,
                            index,
                        )?,
                        WriteRequest::SetTunnelNetwork(network) => {
                            self.set_tunnel_network(network, index)?
                        }
                        WriteRequest::PluginInstall(record) => {
                            self.apply_plugin(index, PluginOp::Install(&record))?
                        }
                        WriteRequest::PluginSetEnabled { id, enabled } => {
                            self.apply_plugin(index, PluginOp::SetEnabled { id: &id, enabled })?
                        }
                        WriteRequest::PluginSetConfig {
                            id,
                            config,
                            expected_approved,
                            approved,
                        } => self.apply_plugin(
                            index,
                            PluginOp::SetConfig {
                                id: &id,
                                config: &config,
                                expected_approved: &expected_approved,
                                approved: &approved,
                            },
                        )?,
                        WriteRequest::PluginDelete { id, now } => {
                            self.apply_plugin(index, PluginOp::Delete { id: &id, now })?
                        }
                        WriteRequest::PluginSetWebhook { id, token_hash } => self.apply_plugin(
                            index,
                            PluginOp::SetWebhook {
                                id: &id,
                                token_hash: token_hash.as_deref(),
                            },
                        )?,
                        WriteRequest::PluginSetSuspended { id, suspended } => self.apply_plugin(
                            index,
                            PluginOp::SetSuspended {
                                id: &id,
                                suspended: &suspended,
                            },
                        )?,
                        WriteRequest::PluginState {
                            id,
                            expected_rev,
                            term,
                            puts,
                            routes,
                            port_routes,
                            now,
                        } => self.apply_plugin(
                            index,
                            PluginOp::State {
                                id: &id,
                                expected_rev,
                                tagged_term: term,
                                entry_term,
                                puts: &puts,
                                routes: routes.as_deref(),
                                port_routes: port_routes.as_deref(),
                                now,
                            },
                        )?,
                        WriteRequest::PluginSecretSet {
                            id,
                            slot,
                            sealed,
                            updated_at,
                            actor,
                        } => {
                            let r = self.apply_plugin(
                                index,
                                PluginOp::SecretSet {
                                    id: &id,
                                    slot: &slot,
                                    sealed: &sealed,
                                    updated_at,
                                },
                            )?;
                            if matches!(r, WriteResponse::PluginApplied(_)) {
                                audit("set", &id, &slot, Some(&sealed.key_id), actor.as_deref());
                            }
                            r
                        }
                        WriteRequest::PluginSecretDelete { id, slot, actor } => {
                            let r = self.apply_plugin(
                                index,
                                PluginOp::SecretDelete {
                                    id: &id,
                                    slot: &slot,
                                },
                            )?;
                            if matches!(r, WriteResponse::PluginApplied(_)) {
                                audit("delete", &id, &slot, None, actor.as_deref());
                            }
                            r
                        }
                        WriteRequest::PluginSecretRewrap { items, updated_at } => {
                            let r = self.apply_plugin(
                                index,
                                PluginOp::SecretRewrap {
                                    items: &items,
                                    updated_at,
                                },
                            )?;
                            if let WriteResponse::PluginRewrapped(skipped) = &r {
                                for item in items
                                    .iter()
                                    .filter(|i| !skipped.contains(&format!("{}/{}", i.id, i.slot)))
                                {
                                    audit(
                                        "rewrap",
                                        &item.id,
                                        &item.slot,
                                        Some(&item.sealed.key_id),
                                        None,
                                    );
                                }
                            }
                            r
                        }
                        WriteRequest::Acme(op) => {
                            let applied = self
                                .acme
                                .apply_at(index, entry_term, &op)
                                .map_err(|e| StorageIOError::write_state_machine(&e))?;
                            if let crate::acme::Applied::Invalid(why) = &applied {
                                tracing::warn!(index, %why, "refused a malformed acme entry");
                            }
                            WriteResponse::AcmeResult(applied)
                        }
                        WriteRequest::Ui(op) => {
                            let applied = self
                                .ui
                                .apply_at(index, &op)
                                .map_err(|e| StorageIOError::write_state_machine(&e))?;
                            if let crate::ui_data::Applied::Invalid(why) = &applied {
                                tracing::warn!(index, %why, "refused a malformed ui entry");
                            }
                            WriteResponse::UiResult(applied)
                        }
                        WriteRequest::Import(content) => {
                            let response = import::apply_import(
                                &self.peers,
                                &self.proxy_peers,
                                &self.book,
                                &self.cluster,
                                &content,
                                index,
                            )?;
                            self.warn_if_unimported(&content);
                            response
                        }
                    }
                }
                EntryPayload::Membership(ref membership) => {
                    meta.last_membership =
                        StoredMembership::new(Some(entry.log_id), membership.clone());
                    WriteResponse::Revision(None)
                }
            };
            out.push(response);
        }

        // Persisted before returning — the "state machine flushes to disk
        // before returning from apply()" option `RaftLogStorage::
        // save_committed`'s doc names, which means the log store's default
        // (never persisting `committed`) is correct as-is.
        self.write_meta(&meta)?;
        if config_changed {
            self.purge_secrets();
        }
        Ok(out)
    }

    async fn get_snapshot_builder(&mut self) -> Self::SnapshotBuilder {
        SnapshotBuilder {
            copy: self.copy(),
            snapshots: self.snapshots.clone(),
            state: Arc::clone(self),
        }
    }

    async fn begin_receiving_snapshot(
        &mut self,
    ) -> Result<Box<std::io::Cursor<Vec<u8>>>, StorageError<NodeId>> {
        Ok(Box::new(std::io::Cursor::new(Vec::new())))
    }

    async fn install_snapshot(
        &mut self,
        meta: &SnapshotMeta<NodeId, openraft::BasicNode>,
        snapshot: Box<std::io::Cursor<Vec<u8>>>,
    ) -> Result<(), StorageError<NodeId>> {
        let content = decode_snapshot(snapshot.get_ref())
            .map_err(|e| StorageIOError::read_snapshot(Some(meta.signature()), &e))?;

        // Stores first, HA meta second: a crash in between leaves stores
        // whose `applied_index` already covers the snapshot, so the entries
        // openraft re-delivers from the older `last_applied_log` are
        // skipped rather than applied twice.
        self.replace_stores(&content)?;
        self.write_meta(&SmMeta {
            last_applied_log: meta.last_log_id,
            last_membership: meta.last_membership.clone(),
        })?;
        save_snapshot(&self.snapshots, meta, snapshot.get_ref())?;
        // A leader that has not scrubbed yet (an older build) sends plaintext history: scrub what
        // was installed, in the stores, the saved snapshot and the log entries kept here.
        self.config.redact_retired();
        self.purge_secrets();
        Ok(())
    }

    async fn get_current_snapshot(
        &mut self,
    ) -> Result<Option<Snapshot<TypeConfig>>, StorageError<NodeId>> {
        // Both keys in one transaction, so a concurrent `save_snapshot`
        // can never pair one snapshot's meta with another's data.
        let stored = self
            .snapshots
            .transaction(|t| {
                Ok::<_, ConflictableTransactionError<std::convert::Infallible>>(
                    match (t.get(SNAPSHOT_META_KEY)?, t.get(SNAPSHOT_DATA_KEY)?) {
                        (Some(meta), Some(data)) => Some((meta, data)),
                        _ => None,
                    },
                )
            })
            .map_err(|e| match e {
                TransactionError::Storage(e) => StorageIOError::read_snapshot(None, &e),
                TransactionError::Abort(never) => match never {},
            })?;
        let Some((meta, data)) = stored else {
            return Ok(None);
        };
        let meta: SnapshotMeta<NodeId, openraft::BasicNode> =
            serde_json::from_slice(&meta).map_err(|e| StorageIOError::read_snapshot(None, &e))?;
        Ok(Some(Snapshot {
            meta,
            snapshot: Box::new(std::io::Cursor::new(data.to_vec())),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::addresses::{
        api::claim_error_response, expand_backends, AddressBook, ClaimError, Network, Outcome,
        Rejection, Role as AddrRole,
    };
    use crate::peers::PeerRegistration;
    use crate::proxy_peers::ProxyRegistration;
    use crate::role::{Role, RoleHandle};
    use crate::store::Store;
    use axum::http::StatusCode;
    use openraft::{CommittedLeaderId, EntryPayload};
    use std::net::IpAddr;

    struct TestDirs {
        _stores: tempfile::TempDir,
        ha: tempfile::TempDir,
    }

    /// Every store the state machine drives, freshly opened under one
    /// temporary directory. The address book is opened **without** a
    /// network: HA claims must take theirs from the replicated cluster
    /// state, never from the book.
    fn open_sm(db: &crate::kv::Db) -> (StateMachineStore, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let store = |sub: &str| Arc::new(Store::open(&dir.path().join(sub)).unwrap());
        let config = Arc::new(AppState::new(
            store("config"),
            None,
            RoleHandle::new(Role::Standalone),
        ));
        let intent = Arc::new(IntentState::new(
            store("intent"),
            RoleHandle::new(Role::Standalone),
            None,
        ));
        let book = Arc::new(AddressBook::open(&dir.path().join("addresses"), None).unwrap());
        let peers = Arc::new(PeersState::new(store("peers"), None, book.clone()));
        let proxy_peers = Arc::new(ProxyPeersState::new(
            store("proxy-peers"),
            None,
            book.clone(),
        ));
        let sm = StateMachineStore::open(
            db,
            config,
            intent,
            Registries {
                peers,
                proxy_peers,
                book,
            },
        )
        .unwrap();
        (sm, dir)
    }

    fn test_sm() -> (Arc<StateMachineStore>, TestDirs) {
        let ha_dir = tempfile::tempdir().unwrap();
        let db = crate::kv::Db::open(ha_dir.path()).unwrap();
        let (sm, stores) = open_sm(&db);
        (
            Arc::new(sm),
            TestDirs {
                _stores: stores,
                ha: ha_dir,
            },
        )
    }

    fn blank_entry(index: u64) -> Entry<TypeConfig> {
        Entry {
            log_id: LogId::new(CommittedLeaderId::new(1, 0), index),
            payload: EntryPayload::Blank,
        }
    }

    fn normal_entry(index: u64, req: WriteRequest) -> Entry<TypeConfig> {
        Entry {
            log_id: LogId::new(CommittedLeaderId::new(1, 0), index),
            payload: EntryPayload::Normal(req),
        }
    }

    #[tokio::test]
    async fn applying_a_config_write_lands_it_in_the_config_store() {
        let (mut sm, _dirs) = test_sm();
        let entries = vec![normal_entry(
            1,
            WriteRequest::Config {
                bytes: b"pools: []".to_vec(),
                stage: crate::api::Stage::promoted(),
                actor: None,
                trial: None,
            },
        )];
        let responses = sm.apply(entries).await.unwrap();
        assert_eq!(responses[0], WriteResponse::Revision(Some(1)));

        let (revision, bytes) = sm.config.store.current().unwrap().unwrap();
        assert_eq!(revision, 1);
        assert_eq!(bytes, b"pools: []");
    }

    #[tokio::test]
    async fn applying_an_intent_write_lands_it_in_the_intent_store_not_config() {
        let (mut sm, _dirs) = test_sm();
        let entries = vec![normal_entry(
            1,
            WriteRequest::Intent(br#"{"op":"backend_add"}"#.to_vec()),
        )];
        sm.apply(entries).await.unwrap();

        assert!(sm.config.store.current().unwrap().is_none());
        assert!(sm.intent.store.current().unwrap().is_some());
    }

    #[tokio::test]
    async fn a_blank_entry_updates_last_applied_but_writes_nothing() {
        let (mut sm, _dirs) = test_sm();
        let responses = sm.apply(vec![blank_entry(1)]).await.unwrap();
        assert_eq!(responses[0], WriteResponse::Revision(None));

        let (last_applied, _) = sm.applied_state().await.unwrap();
        assert_eq!(last_applied.unwrap().index, 1);
    }

    #[tokio::test]
    async fn applied_state_persists_across_a_reopen() {
        let (mut sm, dirs) = test_sm();
        sm.apply(vec![blank_entry(5)]).await.unwrap();
        drop(sm);

        // Re-`open` the exact same `kv` db path a process restart would —
        // the other `Store`s are reopened fresh too, but that's fine here:
        // this test is only checking the HA meta tree (`last_applied_log`),
        // not the stores' content.
        let (mut reopened, _r) = reopen_ha(&dirs);

        let (last_applied, _) = reopened.applied_state().await.unwrap();
        assert_eq!(last_applied.unwrap().index, 5);
    }

    #[tokio::test]
    async fn snapshot_round_trip_restores_both_stores() {
        let (mut sm, _dirs) = test_sm();
        sm.apply(vec![normal_entry(
            1,
            WriteRequest::Config {
                bytes: b"pools: []".to_vec(),
                stage: crate::api::Stage::promoted(),
                actor: None,
                trial: None,
            },
        )])
        .await
        .unwrap();
        sm.apply(vec![normal_entry(
            2,
            WriteRequest::Intent(br#"{"op":"backend_add"}"#.to_vec()),
        )])
        .await
        .unwrap();

        let snapshot = sm
            .get_snapshot_builder()
            .await
            .build_snapshot()
            .await
            .unwrap();

        // Install onto a fresh, empty state machine.
        let (mut fresh, _dirs2) = test_sm();
        fresh
            .install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .unwrap();

        assert_eq!(
            fresh.config.store.current().unwrap().unwrap().1,
            b"pools: []"
        );
        assert!(fresh.intent.store.current().unwrap().is_some());
    }

    #[tokio::test]
    async fn replaying_an_applied_config_entry_writes_no_second_revision() {
        let (mut sm, _dirs) = test_sm();
        sm.apply(vec![normal_entry(
            1,
            WriteRequest::Config {
                bytes: b"pools: []".to_vec(),
                stage: crate::api::Stage::promoted(),
                actor: None,
                trial: None,
            },
        )])
        .await
        .unwrap();

        // What openraft does when `write_meta` was lost to a crash: hands
        // the very same entry to `apply` again.
        let replay = sm
            .config
            .apply_entry(
                1,
                b"pools: []".to_vec(),
                crate::api::Stage::promoted(),
                None,
                None,
            )
            .unwrap();
        assert_eq!(replay, None);
        assert_eq!(sm.config.store.current_revision().unwrap(), Some(1));
    }

    #[tokio::test]
    async fn replaying_an_applied_intent_entry_writes_no_second_revision() {
        let (mut sm, _dirs) = test_sm();
        let op = br#"{"op":"backend_add"}"#.to_vec();
        sm.apply(vec![normal_entry(1, WriteRequest::Intent(op.clone()))])
            .await
            .unwrap();

        let replay = sm.intent.apply_entry(1, op).unwrap();
        assert_eq!(replay, None);
        assert_eq!(sm.intent.store.current_revision().unwrap(), Some(1));
    }

    #[tokio::test]
    async fn stage_and_actor_land_in_the_revision_transaction() {
        let (sm, _dirs) = test_sm();
        let revision = sm
            .config
            .apply_entry(
                1,
                b"pools: []".to_vec(),
                crate::api::Stage::promoted(),
                Some("alice"),
                None,
            )
            .unwrap();
        assert_eq!(revision, Some(1));
        assert_eq!(sm.config.stage_of(1), crate::api::Stage::promoted());
        assert_eq!(sm.config.actor_of(1).as_deref(), Some("alice"));
        assert_eq!(sm.config.store.applied_index().unwrap(), Some(1));
    }

    #[tokio::test]
    async fn replaying_a_promote_entry_is_skipped_and_the_index_advances() {
        let (mut sm, _dirs) = test_sm();
        sm.apply(vec![
            normal_entry(
                1,
                WriteRequest::Config {
                    bytes: b"pools: []".to_vec(),
                    stage: crate::api::Stage {
                        promoted: false,
                        canary_groups: vec!["g".into()],
                    },
                    actor: None,
                    trial: None,
                },
            ),
            normal_entry(2, WriteRequest::Promote(1)),
        ])
        .await
        .unwrap();
        assert!(sm.config.stage_of(1).promoted);
        assert_eq!(sm.config.store.applied_index().unwrap(), Some(2));

        // Put the stage back to "canary" and replay entry 2: it must be
        // skipped entirely, so the stage stays un-promoted.
        sm.config
            .stage
            .insert(
                1u64.to_be_bytes(),
                serde_json::to_vec(&crate::api::Stage {
                    promoted: false,
                    canary_groups: vec!["g".into()],
                })
                .unwrap(),
            )
            .unwrap();
        assert_eq!(sm.config.promote_entry(2, 1, None).unwrap(), None);
        assert!(!sm.config.stage_of(1).promoted);
    }

    fn config_entry(index: u64, bytes: &[u8]) -> Entry<TypeConfig> {
        normal_entry(
            index,
            WriteRequest::Config {
                bytes: bytes.to_vec(),
                stage: crate::api::Stage::promoted(),
                actor: None,
                trial: None,
            },
        )
    }

    /// Reopens the state machine on `dirs`' HA db (config/intent stores
    /// fresh — only the HA trees matter to the callers).
    fn reopen_ha(dirs: &TestDirs) -> (Arc<StateMachineStore>, tempfile::TempDir) {
        let db = crate::store::reopen_when_unlocked(|| crate::kv::Db::open(dirs.ha.path()));
        let (sm, stores) = open_sm(&db);
        (Arc::new(sm), stores)
    }

    #[tokio::test]
    async fn install_replaces_a_non_empty_store() {
        let (mut follower, _f) = test_sm();
        follower
            .apply(vec![
                config_entry(1, b"a"),
                config_entry(2, b"b"),
                config_entry(3, b"stale"),
            ])
            .await
            .unwrap();
        let (mut leader, _l) = test_sm();
        leader
            .apply(vec![config_entry(1, b"a"), config_entry(2, b"b")])
            .await
            .unwrap();

        let snapshot = leader
            .get_snapshot_builder()
            .await
            .build_snapshot()
            .await
            .unwrap();
        follower
            .install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .unwrap();

        let want = leader.config.store.all_revisions().unwrap();
        assert_eq!(want.len(), 2);
        assert_eq!(follower.config.store.all_revisions().unwrap(), want);
        assert_eq!(follower.config.store.current_revision().unwrap(), Some(2));
    }

    #[tokio::test]
    async fn install_rejects_a_snapshot_from_before_the_registries_were_replicated() {
        let (mut leader, _l) = test_sm();
        leader.apply(vec![config_entry(1, b"a")]).await.unwrap();
        let snapshot = leader
            .get_snapshot_builder()
            .await
            .build_snapshot()
            .await
            .unwrap();
        // The format before 2026-10-03 had only the config and intent
        // sections.
        let mut old: serde_json::Value =
            serde_json::from_slice(snapshot.snapshot.get_ref()).unwrap();
        for section in ["peers", "proxy_peers", "book", "cluster"] {
            old.as_object_mut().unwrap().remove(section).unwrap();
        }

        let (mut follower, _f) = test_sm();
        follower
            .apply(vec![config_entry(1, b"mine")])
            .await
            .unwrap();
        let err = follower
            .install_snapshot(
                &snapshot.meta,
                Box::new(std::io::Cursor::new(serde_json::to_vec(&old).unwrap())),
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("snapshot format"),
            "the error names the cause: {err}"
        );
        // Nothing was replaced.
        assert_eq!(follower.config.store.get(1).unwrap().unwrap(), b"mine");
    }

    #[tokio::test]
    async fn install_keeps_revision_numbers_and_metadata() {
        let (mut leader, _l) = test_sm();
        let canary = crate::api::Stage {
            promoted: false,
            canary_groups: vec!["g".into()],
        };
        leader
            .apply(vec![normal_entry(
                1,
                WriteRequest::Config {
                    bytes: b"a".to_vec(),
                    stage: canary.clone(),
                    actor: Some("bob".into()),
                    trial: None,
                },
            )])
            .await
            .unwrap();

        let snapshot = leader
            .get_snapshot_builder()
            .await
            .build_snapshot()
            .await
            .unwrap();
        let (mut follower, _f) = test_sm();
        follower
            .install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .unwrap();

        assert_eq!(follower.config.store.get(1).unwrap().unwrap(), b"a");
        assert_eq!(follower.config.stage_of(1), canary);
        assert_eq!(follower.config.actor_of(1).as_deref(), Some("bob"));
        assert_eq!(follower.config.store.applied_index().unwrap(), Some(1));
        let (last_applied, _) = follower.applied_state().await.unwrap();
        assert_eq!(last_applied.unwrap().index, 1);
    }

    #[tokio::test]
    async fn current_snapshot_is_the_last_built_one() {
        let (mut sm, dirs) = test_sm();
        sm.apply(vec![config_entry(1, b"a")]).await.unwrap();
        let built = sm
            .get_snapshot_builder()
            .await
            .build_snapshot()
            .await
            .unwrap();

        let current = sm.get_current_snapshot().await.unwrap().unwrap();
        assert_eq!(current.meta.snapshot_id, built.meta.snapshot_id);
        drop(sm);

        let (mut reopened, _r) = reopen_ha(&dirs);
        let current = reopened.get_current_snapshot().await.unwrap().unwrap();
        assert_eq!(current.meta.snapshot_id, built.meta.snapshot_id);
        assert_eq!(current.meta.last_log_id, built.meta.last_log_id);
        assert_eq!(current.snapshot.get_ref(), built.snapshot.get_ref());
    }

    #[tokio::test]
    async fn a_late_build_never_replaces_a_newer_installed_snapshot() {
        // openraft runs `build_snapshot` in a spawned task, concurrently
        // with `install_snapshot` on the state-machine worker.
        let (mut sm, dirs) = test_sm();
        sm.apply((1..=3).map(|i| config_entry(i, format!("c{i}").as_bytes())))
            .await
            .unwrap();
        let mut late_builder = sm.get_snapshot_builder().await;

        let (mut leader, _l) = test_sm();
        leader
            .apply((1..=5).map(|i| config_entry(i, format!("c{i}").as_bytes())))
            .await
            .unwrap();
        let newer = leader
            .get_snapshot_builder()
            .await
            .build_snapshot()
            .await
            .unwrap();
        sm.install_snapshot(&newer.meta, newer.snapshot)
            .await
            .unwrap();

        let late = late_builder.build_snapshot().await.unwrap();
        assert_eq!(late.meta.last_log_id.unwrap().index, 3);

        let current = sm.get_current_snapshot().await.unwrap().unwrap();
        assert_eq!(current.meta.snapshot_id, newer.meta.snapshot_id);
        assert_eq!(current.meta.last_log_id.unwrap().index, 5);
        drop((sm, late_builder));

        let (mut reopened, _r) = reopen_ha(&dirs);
        let current = reopened.get_current_snapshot().await.unwrap().unwrap();
        assert_eq!(current.meta.last_log_id.unwrap().index, 5);
    }

    #[tokio::test]
    async fn a_builder_is_not_affected_by_later_applies() {
        let (mut leader, _l) = test_sm();
        leader
            .apply((1..=3).map(|i| config_entry(i, format!("c{i}").as_bytes())))
            .await
            .unwrap();
        let mut builder = leader.get_snapshot_builder().await;
        leader
            .apply((4..=6).map(|i| config_entry(i, format!("c{i}").as_bytes())))
            .await
            .unwrap();

        let snapshot = builder.build_snapshot().await.unwrap();
        assert_eq!(snapshot.meta.last_log_id.unwrap().index, 3);
        let content: SnapshotContent = serde_json::from_slice(snapshot.snapshot.get_ref()).unwrap();
        assert_eq!(content.config.len(), 3);
        assert_eq!(content.config_applied, Some(3));

        let (mut fresh, _f) = test_sm();
        fresh
            .install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .unwrap();
        fresh
            .apply((4..=6).map(|i| config_entry(i, format!("c{i}").as_bytes())))
            .await
            .unwrap();
        assert_eq!(
            fresh.config.store.all_revisions().unwrap(),
            leader.config.store.all_revisions().unwrap()
        );
    }

    #[tokio::test]
    async fn a_promote_of_a_missing_revision_still_advances_the_index() {
        let (mut sm, _dirs) = test_sm();
        let responses = sm
            .apply(vec![normal_entry(1, WriteRequest::Promote(99))])
            .await
            .unwrap();
        assert_eq!(responses[0], WriteResponse::Revision(Some(99)));
        assert_eq!(sm.config.store.applied_index().unwrap(), Some(1));
        assert_eq!(sm.config.store.current_revision().unwrap(), None);
    }

    fn relay_config(index: u64, bytes: &[u8], parent_revision: u64) -> Entry<TypeConfig> {
        normal_entry(
            index,
            WriteRequest::RelayConfig {
                bytes: bytes.to_vec(),
                parent_revision,
            },
        )
    }

    fn relay_intent(index: u64, bytes: &[u8], parent_revision: u64) -> Entry<TypeConfig> {
        normal_entry(
            index,
            WriteRequest::RelayIntent {
                bytes: bytes.to_vec(),
                parent_revision,
            },
        )
    }

    #[tokio::test]
    async fn a_relayed_entry_lands_with_its_cursor_and_a_duplicate_is_skipped() {
        let (mut sm, _dirs) = test_sm();
        let responses = sm
            .apply(vec![
                relay_config(1, b"c7", 7),
                relay_intent(2, br#"{"op":"a"}"#, 4),
                // A deposed leader's proposal that committed after its
                // successor's: the parent revision is not above the cursor.
                relay_config(3, b"c7-again", 7),
                relay_config(4, b"c6-stale", 6),
                relay_intent(5, br#"{"op":"a"}"#, 4),
                relay_config(6, b"c8", 8),
            ])
            .await
            .unwrap();
        assert_eq!(
            responses,
            vec![
                WriteResponse::Revision(Some(1)),
                WriteResponse::Revision(Some(1)),
                WriteResponse::Revision(None),
                WriteResponse::Revision(None),
                WriteResponse::Revision(None),
                WriteResponse::Revision(Some(2)),
            ]
        );
        assert_eq!(sm.config.relay.get().unwrap(), 8);
        assert_eq!(sm.intent.relay.get().unwrap(), 4);
        assert_eq!(
            sm.config.store.all_revisions().unwrap(),
            vec![(1, b"c7".to_vec()), (2, b"c8".to_vec())]
        );
        assert!(
            sm.config.stage_of(1).promoted,
            "a relayed revision is promoted"
        );
        // Skipped entries still advance the applied index.
        assert_eq!(sm.config.store.applied_index().unwrap(), Some(6));
        assert_eq!(sm.intent.store.applied_index().unwrap(), Some(5));
    }

    #[tokio::test]
    async fn a_replayed_relay_entry_after_a_crash_writes_nothing() {
        let (mut sm, _dirs) = test_sm();
        sm.apply(vec![relay_config(1, b"c7", 7)]).await.unwrap();
        // openraft re-delivers entries after a crash that lost
        // `last_applied_log`.
        let again = sm.apply(vec![relay_config(1, b"c7", 7)]).await.unwrap();
        assert_eq!(again[0], WriteResponse::Revision(None));
        assert_eq!(sm.config.store.current_revision().unwrap(), Some(1));
    }

    #[tokio::test]
    async fn a_snapshot_carries_the_relay_cursors() {
        let (mut leader, _l) = test_sm();
        leader
            .apply(vec![
                relay_config(1, b"c7", 7),
                relay_intent(2, br#"{"op":"a"}"#, 4),
            ])
            .await
            .unwrap();
        let snapshot = leader
            .get_snapshot_builder()
            .await
            .build_snapshot()
            .await
            .unwrap();

        let (mut follower, _f) = test_sm();
        follower
            .install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .unwrap();
        assert_eq!(follower.config.relay.get().unwrap(), 7);
        assert_eq!(follower.intent.relay.get().unwrap(), 4);

        // The follower, elected leader, resumes where the group left off:
        // the revision it already holds is a duplicate, the next is not.
        let responses = follower
            .apply(vec![relay_config(3, b"c7", 7), relay_config(4, b"c8", 8)])
            .await
            .unwrap();
        assert_eq!(responses[0], WriteResponse::Revision(None));
        assert_eq!(responses[1], WriteResponse::Revision(Some(2)));
    }

    // ---- Registry entries (Task 5) ----

    const NOW: u64 = 1_000;

    fn origin(name: &str, address: Option<&str>, backends: &[&str]) -> PeerRegistration {
        PeerRegistration {
            name: name.into(),
            pubkey: crate::registry::test_pubkey(name),
            endpoint: None,
            backends: backends
                .iter()
                .map(std::string::ToString::to_string)
                .collect(),
            tunnel_address: address.map(Into::into),
            psk_secret: None,
        }
    }

    fn proxy(name: &str, address: Option<&str>) -> ProxyRegistration {
        ProxyRegistration {
            name: name.into(),
            pubkey: crate::registry::test_pubkey(name),
            endpoint: "203.0.113.1:51820".into(),
            tunnel_address: address.map(Into::into),
            boot_id: None,
            max_config_schema: None,
            refresh_sec: None,
        }
    }

    fn register_origin(reg: PeerRegistration, now: u64) -> WriteRequest {
        WriteRequest::RegisterOrigin { reg, now }
    }

    async fn apply_one(
        sm: &mut Arc<StateMachineStore>,
        index: u64,
        req: WriteRequest,
    ) -> WriteResponse {
        sm.apply(vec![normal_entry(index, req)])
            .await
            .unwrap()
            .remove(0)
    }

    /// A state machine whose cluster recorded `network` at index 1.
    async fn sm_with_network(network: &str) -> (Arc<StateMachineStore>, TestDirs) {
        let (mut sm, dirs) = test_sm();
        let response = apply_one(
            &mut sm,
            1,
            WriteRequest::SetTunnelNetwork(Some(network.into())),
        )
        .await;
        assert_eq!(response, WriteResponse::Recorded);
        (sm, dirs)
    }

    /// The mixed entries 2..=21 of `two_state_machines_fed_the_same_entries_agree`.
    fn mixed_entries() -> Vec<Entry<TypeConfig>> {
        (2u64..=21)
            .map(|i| {
                let now = NOW + i;
                let req = match i % 4 {
                    0 => register_origin(origin(&format!("o{}", i % 5), None, &[":25565"]), now),
                    1 => WriteRequest::RegisterProxy {
                        reg: proxy(&format!("p{}", i % 3), None),
                        now,
                    },
                    2 => WriteRequest::Release {
                        role: AddrRole::Origin,
                        name: format!("o{}", (i + 1) % 5),
                    },
                    _ => WriteRequest::Touch {
                        role: AddrRole::Proxy,
                        name: format!("p{}", i % 3),
                        now,
                    },
                };
                normal_entry(i, req)
            })
            .collect()
    }

    #[tokio::test]
    async fn two_state_machines_fed_the_same_entries_agree() {
        let (mut a, _a) = sm_with_network("10.60.0.0/24").await;
        let (mut b, _b) = sm_with_network("10.60.0.0/24").await;
        let ra = a.apply(mixed_entries()).await.unwrap();
        let rb = b.apply(mixed_entries()).await.unwrap();
        assert_eq!(ra, rb);
        assert!(ra
            .iter()
            .any(|r| matches!(r, WriteResponse::Registered { .. })));

        assert_eq!(
            a.peers.all_current().unwrap(),
            b.peers.all_current().unwrap()
        );
        assert_eq!(
            a.proxy_peers.all_current().unwrap(),
            b.proxy_peers.all_current().unwrap()
        );
        assert!(!a.proxy_peers.all_current().unwrap().is_empty());
        assert_eq!(a.book.entries().unwrap(), b.book.entries().unwrap());
        assert!(!a.book.entries().unwrap().is_empty());
        assert_eq!(
            a.peers.store.all_revisions().unwrap(),
            b.peers.store.all_revisions().unwrap()
        );
        assert_eq!(
            a.proxy_peers.store.all_revisions().unwrap(),
            b.proxy_peers.store.all_revisions().unwrap()
        );
    }

    #[tokio::test]
    async fn interleaved_registrations_never_share_an_address() {
        let (mut sm, _d) = sm_with_network("10.60.0.0/24").await;
        let entries: Vec<_> = (0..64u64)
            .map(|i| {
                normal_entry(
                    i + 2,
                    register_origin(origin(&format!("o{i}"), None, &[]), NOW),
                )
            })
            .collect();
        let responses = sm.apply(entries).await.unwrap();
        let addresses: std::collections::HashSet<IpAddr> = responses
            .iter()
            .map(|r| match r {
                WriteResponse::Registered { address, .. } => *address,
                other => panic!("expected a registration, got {other:?}"),
            })
            .collect();
        assert_eq!(addresses.len(), 64);
    }

    #[tokio::test]
    async fn rejections_match_the_non_ha_handler() {
        let net = Network::parse("10.60.0.0/24").unwrap();
        let (mut sm, _d) = sm_with_network("10.60.0.0/24").await;
        // The same claims through the non-HA path, on a book of its own.
        let dir = tempfile::tempdir().unwrap();
        let direct = AddressBook::open(dir.path(), Some(net)).unwrap();
        let direct_claim = |reg: &PeerRegistration| -> Result<(), Rejection> {
            let a = direct
                .claim(AddrRole::Origin, &reg.name, reg.requested_address(), NOW)
                .map_err(|e| match e {
                    ClaimError::Rejected(r) => r,
                    ClaimError::Storage(e) => panic!("storage: {e}"),
                })?;
            expand_backends(&reg.backends, a.address).map_err(Rejection::BackendHost)?;
            Ok(())
        };

        let holder = origin("a", Some("10.60.0.5"), &[]);
        direct_claim(&holder).unwrap();
        assert!(matches!(
            apply_one(&mut sm, 2, register_origin(holder, NOW)).await,
            WriteResponse::Registered { .. }
        ));

        let cases = [
            (origin("b", Some("10.60.0.5"), &[]), StatusCode::CONFLICT),
            (origin("a", Some("10.60.0.6"), &[]), StatusCode::CONFLICT),
            (
                origin("c", Some("10.61.0.1"), &[]),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                origin("d", None, &["10.60.0.99:25565"]),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
        ];
        for (i, (reg, status)) in cases.into_iter().enumerate() {
            let want = direct_claim(&reg).unwrap_err();
            let got = apply_one(&mut sm, 3 + i as u64, register_origin(reg, NOW)).await;
            assert_eq!(got, WriteResponse::Rejected(want.clone()));
            assert_eq!(
                claim_error_response(&ClaimError::Rejected(want)).status(),
                status
            );
        }
        // The backend-host rejection keeps the claim, as the handler does.
        assert!(sm.book.get(AddrRole::Origin, "d").unwrap().is_some());
        assert_eq!(sm.peers.current_for("d").unwrap(), None);
        assert_eq!(sm.peers.store.applied_index().unwrap(), Some(6));
        assert_eq!(sm.book.applied_index().unwrap(), Some(6));
    }

    #[tokio::test]
    async fn a_crash_between_book_and_registry_completes_from_last_outcome() {
        let net = Network::parse("10.60.0.0/24").unwrap();
        let (mut sm, _d) = sm_with_network("10.60.0.0/24").await;
        // The book step of entry 9 ran; the crash lost the registry step.
        let granted = match sm
            .book
            .claim_at(AddrRole::Origin, "a", None, NOW, Some(net), 9)
            .unwrap()
        {
            Outcome::Granted(a) => a,
            other => panic!("expected a grant, got {other:?}"),
        };
        let book_before = sm.book.entries().unwrap();

        let response = apply_one(
            &mut sm,
            9,
            register_origin(origin("a", None, &[":25565"]), NOW),
        )
        .await;
        assert_eq!(
            response,
            WriteResponse::Registered {
                revision: 1,
                address: granted.address
            }
        );
        let stored = sm.peers.current_for("a").unwrap().unwrap();
        assert_eq!(stored.requested_address(), Some(granted.address));
        assert_eq!(stored.backends, vec![format!("{}:25565", granted.address)]);
        assert_eq!(sm.book.entries().unwrap(), book_before);
        assert_eq!(sm.peers.store.applied_index().unwrap(), Some(9));
    }

    #[tokio::test]
    async fn a_storage_failure_is_a_storage_error_not_a_rejection() {
        let (mut sm, _d) = sm_with_network("10.60.0.0/24").await;
        // A corrupt `applied_index` makes every book step fail to read it.
        sm.book
            .meta_tree()
            .insert(b"applied_index", b"bad")
            .unwrap();
        let result = sm
            .apply(vec![normal_entry(
                2,
                register_origin(origin("a", None, &[]), NOW),
            )])
            .await;
        assert!(result.is_err(), "expected a StorageError, got {result:?}");
        assert_eq!(sm.peers.store.applied_index().unwrap(), None);
        assert_eq!(sm.peers.current_for("a").unwrap(), None);
    }

    #[tokio::test]
    async fn a_register_with_a_key_another_name_holds_is_rejected_without_a_claim() {
        let (mut sm, _d) = sm_with_network("10.60.0.0/24").await;
        apply_one(&mut sm, 2, register_origin(origin("first", None, &[]), NOW)).await;
        let entries = || {
            let mut second = origin("second", None, &[]);
            second.pubkey = origin("first", None, &[]).pubkey;
            vec![normal_entry(3, register_origin(second, NOW))]
        };
        let responses = sm.apply(entries()).await.unwrap();
        assert!(matches!(
            responses[0],
            WriteResponse::Rejected(Rejection::PubkeyHeld { .. })
        ));
        assert_eq!(sm.peers.current_for("second").unwrap(), None);
        assert!(sm.book.get(AddrRole::Origin, "second").unwrap().is_none());
        assert_eq!(sm.peers.store.applied_index().unwrap(), Some(3));
        assert_eq!(sm.book.applied_index().unwrap(), Some(3));
        // A replay changes nothing.
        sm.apply(entries()).await.unwrap();
        assert_eq!(sm.peers.current_for("second").unwrap(), None);
        assert!(sm.book.get(AddrRole::Origin, "second").unwrap().is_none());
    }

    #[tokio::test]
    async fn a_rejected_register_then_a_touch_replays_cleanly() {
        let (mut sm, _d) = sm_with_network("10.60.0.0/24").await;
        apply_one(
            &mut sm,
            2,
            register_origin(origin("holder", Some("10.60.0.5"), &[]), NOW),
        )
        .await;
        let entries = || {
            vec![
                normal_entry(
                    10,
                    register_origin(origin("other", Some("10.60.0.5"), &[]), NOW),
                ),
                normal_entry(
                    11,
                    WriteRequest::Touch {
                        role: AddrRole::Origin,
                        name: "holder".into(),
                        now: NOW + 50,
                    },
                ),
            ]
        };
        let responses = sm.apply(entries()).await.unwrap();
        assert!(matches!(
            responses[0],
            WriteResponse::Rejected(Rejection::Held { .. })
        ));
        assert_eq!(responses[1], WriteResponse::Touched);

        let revisions = sm.peers.store.all_revisions().unwrap();
        let book = sm.book.entries().unwrap();
        let outcome = sm.book.last_outcome().unwrap();
        sm.apply(entries()).await.unwrap();
        assert_eq!(sm.peers.store.all_revisions().unwrap(), revisions);
        assert_eq!(sm.book.entries().unwrap(), book);
        assert_eq!(sm.book.last_outcome().unwrap(), outcome);
        assert_eq!(sm.peers.store.applied_index().unwrap(), Some(11));
        assert_eq!(sm.book.applied_index().unwrap(), Some(11));
    }

    #[tokio::test]
    async fn expire_frees_an_unseen_owner_and_spares_one_seen_since_the_cutoff() {
        let (mut sm, _d) = sm_with_network("10.60.0.0/24").await;
        apply_one(&mut sm, 2, register_origin(origin("a", None, &[]), NOW)).await;
        let expire = |cutoff| WriteRequest::Expire {
            role: AddrRole::Origin,
            name: "a".into(),
            last_seen_before: cutoff,
        };

        // Seen at NOW: a cutoff at or before NOW leaves it alone.
        assert_eq!(
            apply_one(&mut sm, 3, expire(NOW)).await,
            WriteResponse::NotExpired
        );
        assert!(sm.peers.current_for("a").unwrap().is_some());
        assert_eq!(sm.book.entries().unwrap().len(), 1);

        // A cutoff past NOW releases it, tombstone included.
        let response = apply_one(&mut sm, 4, expire(NOW + 1)).await;
        assert!(
            matches!(
                response,
                WriteResponse::Released {
                    address: Some(_),
                    ..
                }
            ),
            "{response:?}"
        );
        assert_eq!(sm.peers.current_for("a").unwrap(), None);
        assert!(sm.book.entries().unwrap().is_empty());

        // An owner that is already gone is simply not found.
        assert_eq!(
            apply_one(&mut sm, 5, expire(NOW + 1)).await,
            WriteResponse::NotFound
        );
    }

    #[tokio::test]
    async fn an_expire_replay_after_a_registry_only_crash_still_frees_the_address() {
        let (mut sm, _d) = sm_with_network("10.60.0.0/24").await;
        apply_one(&mut sm, 2, register_origin(origin("a", None, &[]), NOW)).await;
        // The crash fell after the registry step: tombstoned, address kept.
        sm.peers.remove_applied("a", Some(3)).unwrap();
        assert_eq!(sm.book.entries().unwrap().len(), 1);
        let response = apply_one(
            &mut sm,
            3,
            WriteRequest::Expire {
                role: AddrRole::Origin,
                name: "a".into(),
                last_seen_before: NOW + 1,
            },
        )
        .await;
        assert_eq!(response, WriteResponse::Revision(None));
        assert!(sm.book.entries().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_registry_entry_before_initialization_is_rejected_not_fatal() {
        let (mut sm, _d) = test_sm();
        let response = apply_one(&mut sm, 1, register_origin(origin("a", None, &[]), NOW)).await;
        assert_eq!(response, WriteResponse::Rejected(Rejection::NotInitialized));
        assert_eq!(sm.peers.store.applied_index().unwrap(), Some(1));
        assert_eq!(sm.book.applied_index().unwrap(), Some(1));
        assert!(sm.book.entries().unwrap().is_empty());
        assert_eq!(sm.peers.store.current_revision().unwrap(), None);
    }

    #[tokio::test]
    async fn snapshot_round_trip_carries_registries_and_the_book() {
        let (mut leader, _l) = sm_with_network("10.60.0.0/24").await;
        let mut moved = origin("a", None, &[]);
        moved.endpoint = Some("198.51.100.1:51820".into());
        leader
            .apply(vec![
                normal_entry(2, register_origin(origin("a", None, &[]), NOW)),
                normal_entry(3, register_origin(moved, NOW + 1)),
                normal_entry(
                    4,
                    WriteRequest::RegisterProxy {
                        reg: proxy("p", None),
                        now: NOW,
                    },
                ),
                normal_entry(
                    5,
                    WriteRequest::Release {
                        role: AddrRole::Origin,
                        name: "a".into(),
                    },
                ),
                normal_entry(6, register_origin(origin("b", None, &[]), NOW + 2)),
            ])
            .await
            .unwrap();
        assert_eq!(leader.peers.store.current_revision().unwrap(), Some(4));

        let snapshot = leader
            .get_snapshot_builder()
            .await
            .build_snapshot()
            .await
            .unwrap();
        let (mut follower, _f) = test_sm();
        follower
            .install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .unwrap();

        for (f, l) in [
            (&follower.peers.store, &leader.peers.store),
            (&follower.proxy_peers.store, &leader.proxy_peers.store),
        ] {
            assert_eq!(f.all_revisions().unwrap(), l.all_revisions().unwrap());
            assert_eq!(f.applied_index().unwrap(), l.applied_index().unwrap());
        }
        // Origin entries advance the peers index only; the proxy registry
        // last absorbed entry 4.
        assert_eq!(follower.peers.store.applied_index().unwrap(), Some(6));
        assert_eq!(follower.proxy_peers.store.applied_index().unwrap(), Some(4));
        assert_eq!(
            follower.peers.current_entry("b").unwrap(),
            leader.peers.current_entry("b").unwrap()
        );
        assert_eq!(follower.peers.current_for("a").unwrap(), None);
        assert_eq!(
            follower.proxy_peers.all_current().unwrap(),
            leader.proxy_peers.all_current().unwrap()
        );
        assert_eq!(
            follower.book.entries().unwrap(),
            leader.book.entries().unwrap()
        );
        assert_eq!(follower.book.applied_index().unwrap(), Some(6));
        assert_eq!(
            follower.book.last_outcome().unwrap(),
            leader.book.last_outcome().unwrap()
        );
        assert_eq!(
            follower.cluster().network().unwrap(),
            Some(Some(Network::parse("10.60.0.0/24").unwrap()))
        );

        // Both continue identically: the next revision is 5 on each.
        let next = || register_origin(origin("c", None, &[]), NOW + 3);
        let on_leader = apply_one(&mut leader, 7, next()).await;
        let on_follower = apply_one(&mut follower, 7, next()).await;
        assert_eq!(on_leader, on_follower);
        assert!(matches!(
            on_follower,
            WriteResponse::Registered { revision: 5, .. }
        ));
    }

    // ---- plugin entries ----

    fn plugin_record(id: &str) -> crate::plugins::InstallRecord {
        crate::plugins::InstallRecord {
            id: id.into(),
            name: "demo".into(),
            sha256: "a".repeat(64),
            size: 3,
            approved: wayhouse_plugin_host::Capabilities::parse(br#"{"log":true}"#).unwrap(),
            config: serde_json::json!({}),
            enabled: true,
            created_at: 1,
            created_by: None,
            webhook: None,
            suspended: std::collections::BTreeSet::default(),
        }
    }

    fn plugin_state(
        id: &str,
        expected_rev: u64,
        term: u64,
        pairs: &[(&str, &[u8])],
    ) -> WriteRequest {
        WriteRequest::PluginState {
            id: id.into(),
            expected_rev,
            term,
            puts: pairs
                .iter()
                .map(|(k, v)| ((*k).to_string(), v.to_vec()))
                .collect(),
            routes: None,
            port_routes: None,
            now: 0,
        }
    }

    const ID_A: &str = "00000000000000aa";
    const ID_X: &str = "00000000000000ab";
    const ID_Y: &str = "00000000000000ac";
    const ID_OLD: &str = "00000000000000ad";
    const ID_NOPE: &str = "00000000000000ae";

    /// Entries are appended by the leader of term 1 in these tests.
    const TERM: u64 = 1;

    #[tokio::test]
    async fn plugin_entries_install_commit_state_toggle_and_delete() {
        let (mut sm, _d) = test_sm();
        let applied = WriteResponse::PluginApplied(None);
        assert_eq!(
            apply_one(&mut sm, 1, WriteRequest::PluginInstall(plugin_record(ID_A))).await,
            applied
        );
        assert_eq!(
            apply_one(&mut sm, 2, plugin_state(ID_A, 0, TERM, &[("n", b"1")])).await,
            WriteResponse::PluginApplied(Some(1)),
            "a state commit answers with the new revision"
        );
        assert_eq!(
            apply_one(&mut sm, 3, plugin_state(ID_A, 1, TERM, &[("n", b"2")])).await,
            WriteResponse::PluginApplied(Some(2))
        );
        let (rev, state) = sm.plugins().state(ID_A).unwrap();
        assert_eq!((rev, state["n"].clone()), (2, b"2".to_vec()));
        assert_eq!(
            apply_one(
                &mut sm,
                4,
                WriteRequest::PluginSetEnabled {
                    id: ID_A.into(),
                    enabled: false
                }
            )
            .await,
            applied
        );
        assert!(!sm.plugins().get(ID_A).unwrap().unwrap().enabled);
        assert_eq!(
            apply_one(
                &mut sm,
                5,
                WriteRequest::PluginDelete {
                    id: ID_A.into(),
                    now: 0
                }
            )
            .await,
            applied
        );
        assert!(sm.plugins().get(ID_A).unwrap().is_none());
        assert_eq!(
            sm.plugins().state(ID_A).unwrap().0,
            0,
            "delete removes state"
        );
    }

    #[tokio::test]
    async fn a_config_entry_applies_once_and_is_stale_after_an_approval_change() {
        let (mut sm, _d) = test_sm();
        let rec = plugin_record(ID_A);
        apply_one(&mut sm, 1, WriteRequest::PluginInstall(rec.clone())).await;
        let wider =
            wayhouse_plugin_host::Capabilities::parse(br#"{"log":true,"state":{"max_bytes":10}}"#)
                .unwrap();
        let set = |id: &str, expected: &wayhouse_plugin_host::Capabilities| {
            WriteRequest::PluginSetConfig {
                id: id.into(),
                config: serde_json::json!({"panel": "q.example"}),
                expected_approved: expected.clone(),
                approved: wider.clone(),
            }
        };
        assert_eq!(
            apply_one(&mut sm, 2, set(ID_A, &rec.approved)).await,
            WriteResponse::PluginApplied(None)
        );
        let got = sm.plugins().get(ID_A).unwrap().unwrap();
        assert_eq!(
            (got.config["panel"].clone(), got.approved),
            ("q.example".into(), wider.clone())
        );
        // A proposal resolved against the old approval no longer applies.
        assert_eq!(
            apply_one(&mut sm, 3, set(ID_A, &rec.approved)).await,
            WriteResponse::PluginRejected(PluginReject::Stale)
        );
        assert_eq!(
            apply_one(&mut sm, 4, set(ID_NOPE, &rec.approved)).await,
            WriteResponse::PluginRejected(PluginReject::NoSuchInstall)
        );
    }

    #[tokio::test]
    async fn plugin_entries_that_cannot_apply_are_rejections_not_errors() {
        let (mut sm, _d) = test_sm();
        let rejected = |r| WriteResponse::PluginRejected(r);
        apply_one(&mut sm, 1, WriteRequest::PluginInstall(plugin_record(ID_A))).await;
        // Same id again.
        assert_eq!(
            apply_one(&mut sm, 2, {
                let mut other = plugin_record(ID_A);
                other.name = "other".into();
                WriteRequest::PluginInstall(other)
            })
            .await,
            rejected(PluginReject::Exists)
        );
        assert_eq!(sm.plugins().get(ID_A).unwrap().unwrap().name, "demo");
        // Stale revision.
        apply_one(&mut sm, 3, plugin_state(ID_A, 0, TERM, &[("n", b"1")])).await;
        assert_eq!(
            apply_one(&mut sm, 4, plugin_state(ID_A, 0, TERM, &[("n", b"9")])).await,
            rejected(PluginReject::Stale)
        );
        // Tagged with another term than the one the entry was appended in.
        assert_eq!(
            apply_one(&mut sm, 5, plugin_state(ID_A, 1, TERM + 1, &[("n", b"9")])).await,
            rejected(PluginReject::WrongTerm)
        );
        assert_eq!(sm.plugins().state(ID_A).unwrap().1["n"], b"1");
        // Unknown installs.
        assert_eq!(
            apply_one(&mut sm, 6, plugin_state(ID_NOPE, 0, TERM, &[("n", b"1")])).await,
            rejected(PluginReject::NoSuchInstall)
        );
        assert_eq!(
            apply_one(
                &mut sm,
                7,
                WriteRequest::PluginSetEnabled {
                    id: ID_NOPE.into(),
                    enabled: true
                }
            )
            .await,
            rejected(PluginReject::NoSuchInstall)
        );
        assert_eq!(
            apply_one(
                &mut sm,
                8,
                WriteRequest::PluginDelete {
                    id: ID_NOPE.into(),
                    now: 0
                }
            )
            .await,
            rejected(PluginReject::NoSuchInstall)
        );
    }

    #[tokio::test]
    async fn a_replayed_plugin_entry_after_a_crash_changes_nothing_and_is_not_stale() {
        let (mut sm, _d) = test_sm();
        let install = || WriteRequest::PluginInstall(plugin_record(ID_A));
        apply_one(&mut sm, 1, install()).await;
        apply_one(&mut sm, 2, plugin_state(ID_A, 0, TERM, &[("n", b"1")])).await;
        // openraft re-delivers entries the lost `last_applied_log` did not cover; the
        // plugin cursor, not the response of the (now stale) entry, absorbs them.
        let replay = WriteResponse::Revision(None);
        assert_eq!(apply_one(&mut sm, 1, install()).await, replay);
        assert_eq!(
            apply_one(&mut sm, 2, plugin_state(ID_A, 0, TERM, &[("n", b"9")])).await,
            replay
        );
        let (rev, state) = sm.plugins().state(ID_A).unwrap();
        assert_eq!((rev, state["n"].clone()), (1, b"1".to_vec()));
        assert_eq!(sm.plugins().applied_index().unwrap(), Some(2));
    }

    #[tokio::test]
    async fn a_malformed_install_or_oversized_state_is_refused_not_applied() {
        let (mut sm, _d) = test_sm();
        let mut bad = plugin_record(ID_A);
        bad.id = "../etc".into();
        assert_eq!(
            apply_one(&mut sm, 1, WriteRequest::PluginInstall(bad)).await,
            WriteResponse::PluginRejected(PluginReject::Invalid)
        );
        assert!(sm.plugins().list().unwrap().is_empty());
        apply_one(&mut sm, 2, WriteRequest::PluginInstall(plugin_record(ID_A))).await;
        let big = vec![0u8; wayhouse_plugin_host::MAX_STATE_BYTES + 1];
        assert_eq!(
            apply_one(&mut sm, 3, plugin_state(ID_A, 0, TERM, &[("n", &big)])).await,
            WriteResponse::PluginRejected(PluginReject::Invalid)
        );
        assert_eq!(sm.plugins().state(ID_A).unwrap().0, 0);
    }

    #[tokio::test]
    async fn two_replicas_applying_the_same_plugin_entries_converge_and_a_snapshot_catches_up() {
        let (mut a, _a) = test_sm();
        let (mut b, _b) = test_sm();
        let log = [
            WriteRequest::PluginInstall(plugin_record(ID_X)),
            WriteRequest::PluginInstall(plugin_record(ID_Y)),
            plugin_state(ID_X, 0, TERM, &[("n", b"1")]),
            plugin_state(ID_X, 1, TERM, &[("n", b"2"), ("m", b"3")]),
            plugin_state(ID_X, 0, TERM, &[("n", b"stale")]),
            WriteRequest::PluginSetEnabled {
                id: ID_Y.into(),
                enabled: false,
            },
            WriteRequest::PluginDelete {
                id: ID_NOPE.into(),
                now: 0,
            },
        ];
        for (i, req) in log.iter().enumerate() {
            let index = i as u64 + 1;
            let on_a = apply_one(&mut a, index, req.clone()).await;
            let on_b = apply_one(&mut b, index, req.clone()).await;
            assert_eq!(on_a, on_b, "entry {index}");
        }
        assert_eq!(
            a.plugins().snapshot().unwrap(),
            b.plugins().snapshot().unwrap()
        );

        // A lagging replica with its own leftovers catches up by snapshot.
        let snapshot = a
            .get_snapshot_builder()
            .await
            .build_snapshot()
            .await
            .unwrap();
        let (mut c, _c) = test_sm();
        apply_one(
            &mut c,
            1,
            WriteRequest::PluginInstall(plugin_record(ID_OLD)),
        )
        .await;
        c.install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .unwrap();
        assert_eq!(
            c.plugins().snapshot().unwrap(),
            a.plugins().snapshot().unwrap()
        );
        assert!(c.plugins().get(ID_OLD).unwrap().is_none());
        assert_eq!(c.plugins().state(ID_X).unwrap().0, 2);
    }

    #[test]
    fn a_snapshot_without_a_plugins_section_decodes_as_no_plugins() {
        let (sm, _d) = test_sm();
        let mut json = serde_json::to_value(&sm.copy().unwrap().content).unwrap();
        json.as_object_mut().unwrap().remove("plugins");
        let content = decode_snapshot(&serde_json::to_vec(&json).unwrap()).unwrap();
        assert_eq!(content.plugins, PluginSnapshot::default());
    }

    // ---- acme entries ----

    fn acme_site(name: &str, host: &str) -> crate::acme::Site {
        crate::acme::Site {
            name: name.into(),
            names: vec![host.into()],
            gateways: vec!["gw1".into()],
            challenge: crate::acme::ChallengeKind::Dns01,
            dns_plugin: "dns".into(),
            challenge_zone: None,
            propagation_timeout_secs: 120,
            enabled: true,
        }
    }

    fn acme_cert(version: u64, host: &str) -> crate::acme::StoredCert {
        crate::acme::StoredCert {
            version,
            chain_pem: "chain".into(),
            sealed_key: crate::plugins::secrets::Sealed {
                key_id: "k".into(),
                nonce: "n".into(),
                ciphertext: "c".into(),
                rev: None,
            },
            not_after: 100,
            issued_at: 1,
            serial: "01".into(),
            names: vec![host.into()],
            untrusted: false,
        }
    }

    #[tokio::test]
    async fn acme_entries_apply_on_every_replica_and_a_snapshot_catches_up() {
        use crate::acme::{AcmeOp, Applied};
        let done = WriteResponse::AcmeResult(Applied::Done);
        let (mut a, _a) = test_sm();
        let (mut b, _b) = test_sm();
        a.acme().seed_gateway("gw1");
        b.acme().seed_gateway("gw1");
        let log = [
            WriteRequest::Acme(AcmeOp::SiteSet(acme_site("web", "a.example.com"))),
            WriteRequest::Acme(AcmeOp::SiteSet(acme_site("dup", "a.example.com"))),
            WriteRequest::Acme(AcmeOp::CertIssued {
                site: "web".into(),
                tagged_term: TERM,
                cert: acme_cert(1, "a.example.com"),
            }),
            WriteRequest::Acme(AcmeOp::CertIssued {
                site: "web".into(),
                tagged_term: TERM + 1,
                cert: acme_cert(2, "a.example.com"),
            }),
        ];
        let want = [
            done.clone(),
            WriteResponse::AcmeResult(Applied::NameTaken("a.example.com".into())),
            done,
            WriteResponse::AcmeResult(Applied::WrongTerm),
        ];
        for (i, req) in log.iter().enumerate() {
            let index = i as u64 + 1;
            let on_a = apply_one(&mut a, index, req.clone()).await;
            let on_b = apply_one(&mut b, index, req.clone()).await;
            assert_eq!(on_a, want[i], "entry {index}");
            assert_eq!(on_a, on_b);
        }
        assert_eq!(a.acme().snapshot().unwrap(), b.acme().snapshot().unwrap());
        assert_eq!(a.acme().cert("web").unwrap().unwrap().version, 1);

        let snapshot = a
            .get_snapshot_builder()
            .await
            .build_snapshot()
            .await
            .unwrap();
        let (mut c, _c) = test_sm();
        c.acme().seed_gateway("gw1");
        apply_one(
            &mut c,
            1,
            WriteRequest::Acme(AcmeOp::SiteSet(acme_site("old", "old.example.com"))),
        )
        .await;
        c.install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .unwrap();
        assert_eq!(c.acme().snapshot().unwrap(), a.acme().snapshot().unwrap());
        assert!(c.acme().site("old").unwrap().is_none());
    }

    fn trial_config(index_bytes: &[u8], trial: Option<crate::confirm::Trial>) -> WriteRequest {
        WriteRequest::Config {
            bytes: index_bytes.to_vec(),
            stage: crate::api::Stage::promoted(),
            actor: None,
            trial,
        }
    }

    #[tokio::test]
    async fn a_promote_with_a_trial_puts_the_staged_revision_on_trial_on_every_replica() {
        let trial = crate::confirm::Trial {
            revert_to: 1,
            deadline_ms: 9_000,
            reasons: vec!["admin_listen".into()],
        };
        let canary = |bytes: &[u8]| WriteRequest::Config {
            bytes: bytes.to_vec(),
            stage: crate::api::Stage::canary("eu".into()),
            actor: None,
            trial: None,
        };
        let (mut a, _a) = test_sm();
        apply_one(&mut a, 1, trial_config(b"pools: []", None)).await;
        apply_one(&mut a, 2, canary(b"pools: [] ")).await;
        assert_eq!(a.config.pending().unwrap(), None);
        let promote = WriteRequest::PromoteTrial {
            revision: 2,
            trial: trial.clone(),
        };
        apply_one(&mut a, 3, promote).await;
        assert_eq!(
            a.config.pending().unwrap(),
            Some(crate::confirm::Pending { revision: 2, trial })
        );
    }

    #[tokio::test]
    async fn a_trial_is_replicated_confirmed_and_carried_in_the_snapshot() {
        let trial = crate::confirm::Trial {
            revert_to: 1,
            deadline_ms: 9_000,
            reasons: vec!["admin_listen".into()],
        };
        let (mut a, _a) = test_sm();
        let (mut b, _b) = test_sm();
        for sm in [&mut a, &mut b] {
            apply_one(sm, 1, trial_config(b"pools: []", None)).await;
            apply_one(sm, 2, trial_config(b"pools: [] ", Some(trial.clone()))).await;
        }
        let want = crate::confirm::Pending {
            revision: 2,
            trial: trial.clone(),
        };
        assert_eq!(a.config.pending().unwrap(), Some(want.clone()));
        assert_eq!(b.config.pending().unwrap(), Some(want.clone()));

        // A replica that catches up by snapshot gets the trial too, and loses a stale one.
        let snapshot = a
            .get_snapshot_builder()
            .await
            .build_snapshot()
            .await
            .unwrap();
        let (mut c, _c) = test_sm();
        apply_one(&mut c, 1, trial_config(b"x", None)).await;
        apply_one(&mut c, 2, trial_config(b"y", Some(trial.clone()))).await;
        apply_one(&mut c, 3, trial_config(b"z", None)).await;
        c.install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .unwrap();
        assert_eq!(c.config.pending().unwrap(), Some(want));

        // Confirming ends it on every replica; a replay changes nothing.
        let confirm = WriteRequest::ConfirmConfig { revision: 2 };
        assert_eq!(
            apply_one(&mut a, 3, confirm.clone()).await,
            WriteResponse::Revision(Some(2))
        );
        assert_eq!(a.config.pending().unwrap(), None);
        // A confirm for a revision that is not on trial answers no revision.
        assert_eq!(
            apply_one(&mut a, 4, confirm).await,
            WriteResponse::Revision(None)
        );
        let snapshot = a
            .get_snapshot_builder()
            .await
            .build_snapshot()
            .await
            .unwrap();
        c.install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .unwrap();
        assert_eq!(
            c.config.pending().unwrap(),
            None,
            "the snapshot clears a stale trial"
        );
    }

    #[tokio::test]
    async fn ui_entries_apply_on_every_replica_and_a_snapshot_catches_up() {
        use crate::ui_data::{Applied, Kind, UiOp};
        let dash = serde_json::json!({"widgets": [{"id": "nodes", "width": 6}]});
        let put = |name: &str, value: serde_json::Value| {
            WriteRequest::Ui(UiOp::Put {
                kind: Kind::Dashboard,
                name: name.into(),
                value,
            })
        };
        let (mut a, _a) = test_sm();
        let (mut b, _b) = test_sm();
        let log = [
            put("ops", dash.clone()),
            put("bad", serde_json::json!({"widgets": 3})),
            WriteRequest::Ui(UiOp::Delete {
                kind: Kind::Dashboard,
                name: "nope".into(),
            }),
        ];
        for (i, req) in log.iter().enumerate() {
            let index = i as u64 + 1;
            let on_a = apply_one(&mut a, index, req.clone()).await;
            assert_eq!(on_a, apply_one(&mut b, index, req.clone()).await);
            match (i, on_a) {
                (0, WriteResponse::UiResult(Applied::Done)) => {}
                (1, WriteResponse::UiResult(Applied::Invalid(_))) => {}
                (2, WriteResponse::UiResult(Applied::NotFound)) => {}
                (_, other) => panic!("entry {index}: {other:?}"),
            }
        }
        assert_eq!(a.ui().snapshot().unwrap(), b.ui().snapshot().unwrap());

        let snapshot = a
            .get_snapshot_builder()
            .await
            .build_snapshot()
            .await
            .unwrap();
        let (mut c, _c) = test_sm();
        apply_one(&mut c, 1, put("old", dash)).await;
        c.install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .unwrap();
        assert_eq!(c.ui().snapshot().unwrap(), a.ui().snapshot().unwrap());
        assert!(c.ui().get(Kind::Dashboard, "old").unwrap().is_none());
    }

    #[tokio::test]
    async fn an_enrollment_code_redeems_once_on_every_replica_and_survives_a_snapshot() {
        use crate::ui_data::{Applied, Kind, UiOp};
        let h = "1".repeat(64);
        let record = serde_json::json!({"role": "agent", "origin": "home", "hash": h,
            "created_at": 1, "expires_at": 1000, "uses": 1, "uses_left": 1});
        let put = WriteRequest::Ui(UiOp::Put {
            kind: Kind::Enrollment,
            name: "abcd1234".into(),
            value: record,
        });
        let redeem = WriteRequest::Ui(UiOp::Redeem {
            id: "abcd1234".into(),
            hash: h.clone(),
            now: 5,
            join_hash: None,
            pool: None,
            name: None,
            psk: None,
            exclusive: false,
        });
        let (mut a, _a) = test_sm();
        let (mut b, _b) = test_sm();
        for (i, req) in [put, redeem.clone(), redeem].into_iter().enumerate() {
            let on_a = apply_one(&mut a, i as u64 + 1, req.clone()).await;
            assert_eq!(on_a, apply_one(&mut b, i as u64 + 1, req).await);
            let want = if i == 2 {
                Applied::Refused
            } else {
                Applied::Done
            };
            assert_eq!(on_a, WriteResponse::UiResult(want), "entry {}", i + 1);
        }
        let snapshot = a
            .get_snapshot_builder()
            .await
            .build_snapshot()
            .await
            .unwrap();
        let (mut c, _c) = test_sm();
        c.install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .unwrap();
        assert_eq!(
            c.ui().get(Kind::Enrollment, "abcd1234").unwrap().unwrap()["uses_left"],
            0
        );
    }

    #[tokio::test]
    async fn a_pool_redeem_gives_every_replica_the_same_node_id_and_child_and_survives_a_snapshot()
    {
        use crate::ui_data::{Applied, Kind, PoolChild, UiOp};
        let h = "1".repeat(64);
        let record = serde_json::json!({"role": "controller", "origin": "ctl-pool", "hash": h,
            "created_at": 1, "expires_at": 1000, "uses": 2, "uses_left": 2, "name_prefix": "ctl-"});
        let put = WriteRequest::Ui(UiOp::Put {
            kind: Kind::Enrollment,
            name: "abcd1234".into(),
            value: record,
        });
        let redeem = |child: &str, name: &str| {
            WriteRequest::Ui(UiOp::Redeem {
                id: "abcd1234".into(),
                hash: h.clone(),
                now: 5,
                join_hash: None,
                name: None,
                psk: None,
                exclusive: false,
                pool: Some(PoolChild {
                    id: child.into(),
                    name: name.into(),
                    join_hash: "2".repeat(64),
                    min_node_id: 4,
                }),
            })
        };
        let (mut a, _a) = test_sm();
        let (mut b, _b) = test_sm();
        let log = [
            put,
            redeem("aaaa0001", "ctl-1"),
            redeem("aaaa0002", "ctl-2"),
        ];
        for (i, req) in log.into_iter().enumerate() {
            let on_a = apply_one(&mut a, i as u64 + 1, req.clone()).await;
            assert_eq!(on_a, apply_one(&mut b, i as u64 + 1, req).await);
            if i > 0 {
                assert_eq!(
                    on_a,
                    WriteResponse::UiResult(Applied::Allocated(3 + i as u64)),
                    "entry {}",
                    i + 1
                );
            }
        }
        let snapshot = a
            .get_snapshot_builder()
            .await
            .build_snapshot()
            .await
            .unwrap();
        let (mut c, _c) = test_sm();
        c.install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .unwrap();
        let child = c.ui().get(Kind::Enrollment, "aaaa0002").unwrap().unwrap();
        assert_eq!(
            (child["origin"].as_str(), child["node_id"].as_u64()),
            (Some("ctl-2"), Some(5))
        );
    }

    #[tokio::test]
    async fn a_cluster_secret_applies_on_every_replica_and_travels_in_a_snapshot_as_ciphertext() {
        use crate::ui_data::{Applied, Kind, UiOp};
        let ring = wayhouse_secrets::Keyring::parse("AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=")
            .unwrap();
        let sealed = ring
            .seal_cluster("gossip-psk", b"correct-horse-battery-staple")
            .unwrap();
        let record = serde_json::json!({
            "key_id": sealed.key_id, "nonce": sealed.nonce, "ciphertext": sealed.ciphertext, "set_at": 5
        });
        let put = WriteRequest::Ui(UiOp::Put {
            kind: Kind::ClusterSecret,
            name: "gossip-psk".into(),
            value: record,
        });
        let (mut a, _a) = test_sm();
        let (mut b, _b) = test_sm();
        let on_a = apply_one(&mut a, 1, put.clone()).await;
        assert_eq!(on_a, WriteResponse::UiResult(Applied::Done));
        assert_eq!(on_a, apply_one(&mut b, 1, put).await);
        let snapshot = a
            .get_snapshot_builder()
            .await
            .build_snapshot()
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&snapshot.snapshot.into_inner()).into_owned();
        assert!(
            text.contains("gossip-psk") && !text.contains("correct-horse"),
            "the snapshot holds ciphertext only"
        );
        assert_eq!(a.ui().snapshot().unwrap(), b.ui().snapshot().unwrap());
        let stored = b
            .ui()
            .get(Kind::ClusterSecret, "gossip-psk")
            .unwrap()
            .unwrap();
        let back = wayhouse_secrets::Sealed {
            key_id: stored["key_id"].as_str().unwrap().into(),
            nonce: stored["nonce"].as_str().unwrap().into(),
            ciphertext: stored["ciphertext"].as_str().unwrap().into(),
            rev: None,
        };
        assert_eq!(
            ring.open_cluster("gossip-psk", &back).unwrap().expose(),
            b"correct-horse-battery-staple"
        );
    }

    #[test]
    fn a_snapshot_without_a_ui_section_decodes_as_no_ui_data() {
        let (sm, _d) = test_sm();
        let mut json = serde_json::to_value(&sm.copy().unwrap().content).unwrap();
        json.as_object_mut().unwrap().remove("ui");
        let content = decode_snapshot(&serde_json::to_vec(&json).unwrap()).unwrap();
        assert_eq!(content.ui, crate::ui_data::UiSnapshot::default());
    }

    #[test]
    fn a_snapshot_without_an_acme_section_decodes_as_no_acme() {
        let (sm, _d) = test_sm();
        let mut json = serde_json::to_value(&sm.copy().unwrap().content).unwrap();
        json.as_object_mut().unwrap().remove("acme");
        let content = decode_snapshot(&serde_json::to_vec(&json).unwrap()).unwrap();
        assert_eq!(content.acme, crate::acme::AcmeSnapshot::default());
    }

    const TOKEN: &str = "plain-admin-token-0123456789";

    fn cfg(tag: &str) -> Vec<u8> {
        format!("# {tag}\nsettings:\n  admin:\n    auth_token: \"{TOKEN}\"\n").into_bytes()
    }

    /// Applies `entries` the way the Raft core does: they are in the log first.
    async fn append_and_apply(sm: &mut Arc<StateMachineStore>, entries: Vec<Entry<TypeConfig>>) {
        for e in &entries {
            sm.log
                .insert(e.log_id.index.to_be_bytes(), serde_json::to_vec(e).unwrap())
                .unwrap();
        }
        sm.apply(entries).await.unwrap();
    }

    fn log_text(sm: &StateMachineStore, index: u64) -> String {
        let raw = sm.log.get(index.to_be_bytes()).unwrap().unwrap();
        let entry: Entry<TypeConfig> = serde_json::from_slice(&raw).unwrap();
        match entry.payload {
            EntryPayload::Normal(WriteRequest::Config { bytes, .. }) => {
                String::from_utf8(bytes).unwrap()
            }
            other => panic!("{other:?}"),
        }
    }

    fn saved_revisions(sm: &StateMachineStore) -> Vec<String> {
        let data = sm.snapshots.get(SNAPSHOT_DATA_KEY).unwrap().unwrap();
        decode_snapshot(&data)
            .unwrap()
            .config
            .into_iter()
            .map(|r| String::from_utf8(r.bytes).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn a_retiring_apply_scrubs_the_log_entry_and_the_saved_snapshot_but_not_the_live_one() {
        let (mut sm, _dirs) = test_sm();
        append_and_apply(&mut sm, vec![config_entry(1, &cfg("one"))]).await;
        sm.get_snapshot_builder()
            .await
            .build_snapshot()
            .await
            .unwrap();
        assert!(saved_revisions(&sm)[0].contains(TOKEN), "live, so whole");
        assert!(log_text(&sm, 1).contains(TOKEN));

        append_and_apply(&mut sm, vec![config_entry(2, &cfg("two"))]).await;

        assert!(!log_text(&sm, 1).contains(TOKEN), "retired entry scrubbed");
        assert!(log_text(&sm, 1).contains("# one"), "and otherwise intact");
        assert!(
            log_text(&sm, 2).contains(TOKEN),
            "the live revision's entry is whole"
        );
        // The saved snapshot only ever held revision 1, now retired.
        let saved = saved_revisions(&sm);
        assert!(saved.len() == 1 && !saved[0].contains(TOKEN), "{saved:?}");
        // The live config store agrees.
        assert!(!String::from_utf8(sm.config.store.get(1).unwrap().unwrap())
            .unwrap()
            .contains(TOKEN));
    }

    #[tokio::test]
    async fn a_pass_does_not_rescan_a_revision_it_already_found_clean() {
        let (mut sm, _dirs) = test_sm();
        append_and_apply(
            &mut sm,
            vec![
                config_entry(1, &cfg("one")),
                config_entry(2, &cfg("two")),
                config_entry(3, &cfg("three")),
            ],
        )
        .await;
        sm.get_snapshot_builder()
            .await
            .build_snapshot()
            .await
            .unwrap();
        let kept = sm.config.kept_bytes().unwrap();
        let (clean, calls) = (CleanRevisions::default(), std::cell::Cell::new(0));
        let counting = |text: &str| {
            calls.set(calls.get() + 1);
            wayhouse_config::redact_secrets(text)
        };
        redact_snapshot(&sm.snapshots, &kept, &clean, &counting).unwrap();
        let first = calls.get();
        assert!(first > 0, "the first pass looks at the retired revisions");
        redact_snapshot(&sm.snapshots, &kept, &clean, &counting).unwrap();
        assert_eq!(
            calls.get(),
            first,
            "the second pass reads nothing it did before"
        );

        // Text that changed under a number already found clean is looked at again.
        let data = sm.snapshots.get(SNAPSHOT_DATA_KEY).unwrap().unwrap();
        let mut content = decode_snapshot(&data).unwrap();
        content.config[0].bytes = cfg("one");
        sm.snapshots
            .insert(SNAPSHOT_DATA_KEY, serde_json::to_vec(&content).unwrap())
            .unwrap();
        assert_eq!(
            redact_snapshot(&sm.snapshots, &kept, &clean, &counting).unwrap(),
            1
        );
        assert!(!saved_revisions(&sm)[0].contains(TOKEN));
    }

    #[tokio::test]
    async fn a_revision_kept_whole_while_live_is_scrubbed_once_it_retires() {
        let (mut sm, _dirs) = test_sm();
        append_and_apply(&mut sm, vec![config_entry(1, &cfg("one"))]).await;
        sm.get_snapshot_builder()
            .await
            .build_snapshot()
            .await
            .unwrap();
        let clean = CleanRevisions::default();
        let scrub = wayhouse_config::redact_secrets;
        // Pass one: revision 1 is live, so it stays whole and must not be remembered as clean.
        let live = sm.config.kept_bytes().unwrap();
        assert_eq!(
            redact_snapshot(&sm.snapshots, &live, &clean, &scrub).unwrap(),
            0
        );
        assert!(saved_revisions(&sm)[0].contains(TOKEN));
        // Pass two: it has retired.
        assert_eq!(
            redact_snapshot(&sm.snapshots, &[], &clean, &scrub).unwrap(),
            1
        );
        assert!(!saved_revisions(&sm)[0].contains(TOKEN));
    }

    #[tokio::test]
    async fn an_entry_this_node_has_not_applied_yet_keeps_its_original() {
        let (mut sm, _dirs) = test_sm();
        append_and_apply(&mut sm, vec![config_entry(1, &cfg("one"))]).await;
        // Entries 2 and 3 are in the log (committed on the leader) but not applied here.
        for (i, tag) in [(2, "two"), (3, "three")] {
            let e = config_entry(i, &cfg(tag));
            sm.log
                .insert(i.to_be_bytes(), serde_json::to_vec(&e).unwrap())
                .unwrap();
        }
        sm.apply(vec![config_entry(2, &cfg("two"))]).await.unwrap();
        assert!(!log_text(&sm, 1).contains(TOKEN));
        assert!(
            log_text(&sm, 3).contains(TOKEN),
            "not applied here: still needed to apply it"
        );
    }

    #[tokio::test]
    async fn a_snapshot_built_before_a_retiring_apply_is_scrubbed_when_it_is_saved() {
        let (mut sm, _dirs) = test_sm();
        append_and_apply(&mut sm, vec![config_entry(1, &cfg("one"))]).await;
        // `openraft` builds in a task of its own: the copy is taken, then an apply lands.
        let mut builder = sm.get_snapshot_builder().await;
        append_and_apply(&mut sm, vec![config_entry(2, &cfg("two"))]).await;
        builder.build_snapshot().await.unwrap();
        let saved = saved_revisions(&sm);
        assert!(
            !saved
                .iter()
                .any(|r| r.contains("# one") && r.contains(TOKEN)),
            "{saved:?}"
        );
    }

    #[tokio::test]
    async fn installing_a_plaintext_snapshot_from_an_old_leader_leaves_nothing_retired_in_plaintext(
    ) {
        let (mut old, _d1) = test_sm();
        append_and_apply(
            &mut old,
            vec![config_entry(1, &cfg("one")), config_entry(2, &cfg("two"))],
        )
        .await;
        let built = old
            .get_snapshot_builder()
            .await
            .build_snapshot()
            .await
            .unwrap();
        // What an older build would have sent: the history in plaintext.
        let mut content = decode_snapshot(built.snapshot.get_ref()).unwrap();
        content.config[0].bytes = cfg("one");
        let data = serde_json::to_vec(&content).unwrap();

        let (mut fresh, _d2) = test_sm();
        fresh
            .install_snapshot(&built.meta, Box::new(std::io::Cursor::new(data)))
            .await
            .unwrap();
        assert!(
            !String::from_utf8(fresh.config.store.get(1).unwrap().unwrap())
                .unwrap()
                .contains(TOKEN)
        );
        assert!(
            String::from_utf8(fresh.config.store.get(2).unwrap().unwrap())
                .unwrap()
                .contains(TOKEN)
        );
        let saved = saved_revisions(&fresh);
        assert!(
            !saved[0].contains(TOKEN) && saved[1].contains(TOKEN),
            "{saved:?}"
        );
    }

    #[tokio::test]
    async fn the_scrub_is_repeatable_after_a_crash_between_the_store_and_the_log() {
        let (mut sm, _dirs) = test_sm();
        append_and_apply(
            &mut sm,
            vec![config_entry(1, &cfg("one")), config_entry(2, &cfg("two"))],
        )
        .await;
        // A crash after the store was scrubbed but before the log entry was: the old text is back.
        sm.log
            .insert(
                1u64.to_be_bytes(),
                serde_json::to_vec(&config_entry(1, &cfg("one"))).unwrap(),
            )
            .unwrap();
        assert!(log_text(&sm, 1).contains(TOKEN));
        // The mark only moves after a pass, so a crash before it leaves the old entry in range.
        sm.meta.remove(LOG_SCRUB_MARK_KEY).unwrap();
        assert!(sm.purge_secrets());
        assert!(!log_text(&sm, 1).contains(TOKEN));
        assert!(
            sm.log_scrub_mark() > 1,
            "the next pass starts above what is done"
        );
        assert!(
            sm.purge_secrets(),
            "a second run finds nothing and succeeds"
        );
    }

    #[tokio::test]
    async fn a_follower_replaying_the_leaders_scrubbed_log_ends_with_the_leaders_store() {
        let (mut leader, _d1) = test_sm();
        append_and_apply(
            &mut leader,
            vec![
                config_entry(1, &cfg("one")),
                config_entry(2, &cfg("two")),
                config_entry(3, &cfg("three")),
            ],
        )
        .await;
        // What the leader would send a follower that is behind: its retained entries, as they are.
        let replay: Vec<Entry<TypeConfig>> = (1..=3)
            .map(|i| {
                let raw = leader.log.get(u64::to_be_bytes(i)).unwrap().unwrap();
                serde_json::from_slice(&raw).unwrap()
            })
            .collect();
        assert!(!log_text(&leader, 1).contains(TOKEN) && log_text(&leader, 3).contains(TOKEN));

        let (mut follower, _d2) = test_sm();
        append_and_apply(&mut follower, replay).await;
        for r in 1..=3 {
            assert_eq!(
                follower.config.store.get(r).unwrap(),
                leader.config.store.get(r).unwrap(),
                "revision {r}"
            );
        }
        assert_eq!(follower.config.store.current_revision().unwrap(), Some(3));
        assert!(
            String::from_utf8(follower.config.store.get(3).unwrap().unwrap())
                .unwrap()
                .contains(TOKEN)
        );
        // Same term and index on every entry, so the log still matches the leader's.
        for r in 1..=3 {
            assert_eq!(
                follower.log.get(u64::to_be_bytes(r)).unwrap(),
                leader.log.get(u64::to_be_bytes(r)).unwrap(),
                "log entry {r}"
            );
        }
    }

    /// A trial that ran out is reverted, and the reverted revision's log entry is scrubbed. A
    /// replica that replays the scrubbed log must still write the revert, or every later revision
    /// has another number there.
    #[tokio::test]
    async fn a_replay_of_a_scrubbed_trial_still_writes_the_revert() {
        let mut on_trial = config_entry(2, &cfg("two"));
        let EntryPayload::Normal(WriteRequest::Config { trial, .. }) = &mut on_trial.payload else {
            panic!("not a config entry");
        };
        *trial = Some(crate::confirm::Trial {
            revert_to: 1,
            deadline_ms: 1,
            reasons: Vec::new(),
        });
        let revert = normal_entry(
            3,
            WriteRequest::RevertConfig {
                revision: 2,
                actor: None,
            },
        );
        let (mut leader, _d1) = test_sm();
        append_and_apply(
            &mut leader,
            vec![
                config_entry(1, &cfg("one")),
                on_trial,
                revert,
                config_entry(4, &cfg("four")),
            ],
        )
        .await;
        assert_eq!(leader.config.store.current_revision().unwrap(), Some(4));
        assert!(
            !log_text(&leader, 2).contains(TOKEN),
            "the entry is scrubbed"
        );
        let replay: Vec<Entry<TypeConfig>> = (1..=4)
            .map(|i| {
                let raw = leader.log.get(u64::to_be_bytes(i)).unwrap().unwrap();
                serde_json::from_slice(&raw).unwrap()
            })
            .collect();

        let (mut follower, _d2) = test_sm();
        append_and_apply(&mut follower, replay).await;
        assert_eq!(follower.config.store.current_revision().unwrap(), Some(4));
        for r in 1..=4 {
            assert_eq!(
                follower.config.store.get(r).unwrap(),
                leader.config.store.get(r).unwrap(),
                "revision {r}"
            );
        }
    }
}
