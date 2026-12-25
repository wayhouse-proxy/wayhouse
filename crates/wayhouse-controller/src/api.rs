//! `POST /config` / `GET /config` — the config submit API (slice 2). Every
//! submission runs the **same `wayhouse_config::parse_str`** (parse + `validate()`)
//! a proxy runs on a file reload before it ever reaches [`Store::put`]; a
//! rejected submission never touches the store, so the previous revision
//! stays current — the same "bad reload keeps the old snapshot" rule the
//! proxy already has, one hop earlier.
//!
//! `GET /config` returns the current revision's raw text. Revision history /
//! diff / rollback (slice 5) build on top of the same [`Store`].
//!
//! `GET /config/subscribe?since=<revision>` (slice 3) is the pull side of
//! Tier 1 (`docs/10` principle 5): a subscriber gets the catch-up range
//! (every revision after `since`, from [`Store::revisions_after`]) then a
//! live tail of whatever [`submit_config`] accepts next, as
//! [server-sent events](https://developer.mozilla.org/en-US/docs/Web/API/Server-sent_events).
//! A lagging subscriber (slow reader vs. a burst of submissions) just
//! re-runs the catch-up query from wherever it left off — `Store` never
//! forgets a revision, so there is no delivery state to track here.
//!
//! Slice 5 adds `GET /config/revisions` (history), `GET
//! /config/revisions/{revision}` (one past revision's raw text), `GET
//! /config/revisions/{revision}/diff[?against=<revision>]` (a line diff
//! against `current`, or another revision), and `POST
//! /config/rollback/{revision}` — which **never rewrites history**, it
//! re-submits that revision's bytes as a brand new one through the same
//! validate-then-[`Store::put`] path `submit_config` uses, so a subscriber
//! sees rollback as just another ordinary revision, no special-casing
//! needed anywhere else. The whole surface is gated by
//! [`wayhouse_http::server::require_bearer`] when `AppState::auth_token` is set.
//!
//! Slice 7 (`docs/10` "Staged / canary rollout (design)") adds **staged
//! rollout on top of the same single, never-forked revision log**: `POST
//! /config?stage=canary&group=<name>` writes a revision that's visible only
//! to subscribers reporting that `group`; `POST /config/promote/{revision}`
//! is the one deliberate exception to "every change is a new revision" — it
//! flips an existing revision's visibility in place rather than minting a
//! new one, since promoting isn't new content. [`Stage`] (a small
//! `{promoted, canary_groups}` record per revision, in its own `stage` tree
//! in the same `kv` database `Store::db` opened, never folded into the
//! revision bytes) is the whole mechanism; "current for group G" is the
//! highest revision that's `promoted` or has `G` in `canary_groups`, found
//! by scanning backward from the top of the log — `Store` itself gains
//! nothing new, it's still exactly the content-agnostic log slice 1 built.

use std::convert::Infallible;
use std::sync::{Arc, PoisonError};

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::middleware;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc};
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::StreamExt;

use crate::confirm::{self, Pending, Trial, Window, PENDING_KEY};
use crate::openapi::ErrorBody;
use crate::role::{Role, RoleHandle};
use crate::store::{Applied, RelayCursor, RevisionBytes, SiblingWrite, Store, StoreError};

/// Capacity of the update-notification broadcast: how many accepted
/// submissions can land between two ticks of a subscriber's tail loop before
/// it has to fall back to re-querying the store. Generous for a control
/// plane (submissions are rare, human-paced events).
const UPDATES_CAPACITY: usize = 64;

/// A revision's rollout visibility (phase 12 slice 7). Stored per revision
/// in `AppState::stage`, a `kv` tree sibling to `Store`'s own — never
/// folded into the revision bytes `Store` holds, so `Store` stays exactly
/// as content-agnostic as it was before this slice.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Stage {
    /// Visible to every subscriber, regardless of `canary_groups`.
    pub promoted: bool,
    /// Visible additionally to a subscriber reporting one of these groups,
    /// even while `promoted` is `false`. A single group per submission in
    /// this release (`POST /config` takes one `?group=`) — the type stays a
    /// `Vec` so `promote`/storage need no shape change if multi-group
    /// canary is added later.
    pub canary_groups: Vec<String>,
}

impl Stage {
    /// Every plain `POST /config` (no `?stage=canary`) and every rollback
    /// gets this — visible to everyone immediately, byte-for-byte the only
    /// behavior that existed before this slice.
    pub fn promoted() -> Self {
        Stage {
            promoted: true,
            canary_groups: Vec::new(),
        }
    }

    /// Visible to nobody: what a revision with a missing or unreadable stage
    /// entry is treated as.
    pub fn hidden() -> Self {
        Stage {
            promoted: false,
            canary_groups: Vec::new(),
        }
    }

    pub(crate) fn canary(group: String) -> Self {
        Stage {
            promoted: false,
            canary_groups: vec![group],
        }
    }

    fn visible_to(&self, group: Option<&str>) -> bool {
        self.promoted || group.is_some_and(|g| self.canary_groups.iter().any(|c| c == g))
    }
}

fn encode_rev(rev: u64) -> [u8; 8] {
    rev.to_be_bytes()
}

fn stage_bytes(stage: &Stage) -> Vec<u8> {
    serde_json::to_vec(stage).expect("Stage always serializes")
}

#[derive(Clone)]
pub struct AppState {
    pub store: Arc<Store>,
    /// Per-revision [`Stage`], keyed the same way `Store`'s own trees are —
    /// see the module doc.
    pub stage: crate::kv::Tree,
    /// Notifies every live subscriber of a newly accepted revision number;
    /// the subscriber re-fetches the bytes from `store` itself (the channel
    /// only ever carries a `u64`, never the config text).
    pub updates: broadcast::Sender<u64>,
    /// Bearer token every `/config*` request must present, or `None` to
    /// leave the API open (`wayhouse_http::server`).
    pub auth_token: crate::Token,
    /// `standalone` (default) accepts writes directly; `slave` (phase 12
    /// slice 1) never does — every revision it holds arrived via
    /// [`crate::parent_client`], which writes the store directly and is the
    /// only caller allowed to bypass this gate. See `crate::role`.
    pub role: RoleHandle,
    /// Per-revision submitter, phase 12 slice 8's audit trail — the
    /// `X-Actor` header `wayhouse-ui` sets on a proxied write, if any. Another
    /// sibling `kv` tree, same pattern as `stage`.
    pub actors: crate::kv::Tree,
    /// The revision on trial, if any (`crate::confirm`): one record, written in the transaction
    /// of the revision it guards.
    pub(crate) pending: crate::kv::Tree,
    /// Makes a confirm and a revert exclusive without HA (with HA the Raft apply is the
    /// serialisation).
    trial_lock: Arc<std::sync::Mutex<()>>,
    /// `Some` when `--ha-peers` is set (phase 12 slice 6): `submit()`
    /// proposes via Raft instead of writing `store` directly. `None` (the
    /// default, `replicas: 1`) is today's behaviour, byte-for-byte.
    pub ha: Option<Arc<crate::ha::HaHandle>>,
    /// How far this tier's upward relay got in the parent's config log
    /// (`slave` role only; stays `0` otherwise). Lands in the same
    /// transaction as the revision it covers.
    pub relay: RelayCursor,
    /// The lowest config schema any live proxy supports (`Ok(None)`: no live
    /// proxy, no limit; `Err`: the registry cannot be read, writes are refused):
    /// `POST /config` refuses a document above it, so a mixed fleet never
    /// receives one it must reject.
    schema_floor: Option<SchemaFloor>,
    /// One permit per live `GET /config/subscribe` stream ([`MAX_SUBSCRIBERS`]); a stream past
    /// the cap is refused with `503` instead of piling up workers.
    subscribers: Arc<tokio::sync::Semaphore>,
}

/// Most concurrent `GET /config/subscribe` streams. A fleet has one per proxy and tier, far
/// below this.
const MAX_SUBSCRIBERS: usize = 1024;
/// Revisions read from the store per catch-up page.
const CATCH_UP_PAGE: usize = 256;

/// See [`AppState::with_schema_floor`].
pub type SchemaFloor = Arc<dyn Fn() -> Result<Option<u32>, String> + Send + Sync>;

impl AppState {
    pub fn try_new(
        store: Arc<Store>,
        auth_token: crate::Token,
        role: RoleHandle,
    ) -> Result<Self, StoreError> {
        let (updates, _rx) = broadcast::channel(UPDATES_CAPACITY);
        // A sibling tree in the exact same `kv` database `store` opened —
        // see `Store::db`'s doc.
        let store_db = store.db().clone();
        let stage = store_db.open_tree("stage")?;
        let actors = store_db.open_tree("actors")?;
        let pending = store_db.open_tree("config_pending")?;
        let state = AppState {
            store,
            stage,
            updates,
            auth_token,
            role,
            actors,
            pending,
            trial_lock: Arc::default(),
            ha: None,
            relay: RelayCursor::open(&store_db)?,
            schema_floor: None,
            subscribers: Arc::new(tokio::sync::Semaphore::new(MAX_SUBSCRIBERS)),
        };
        // Revisions written before this build, or before a crash, are caught up here.
        state.redact_retired();
        Ok(state)
    }

    /// Test convenience: [`Self::try_new`] on a store that is known to open.
    #[cfg(test)]
    pub fn new(store: Arc<Store>, auth_token: crate::Token, role: RoleHandle) -> Self {
        Self::try_new(store, auth_token, role).expect("opening the sibling trees")
    }

    /// Gate submissions on the lowest config schema the live proxies support
    /// (`RegistryState::min_live_config_schema`).
    pub fn with_schema_floor(mut self, floor: SchemaFloor) -> Self {
        self.schema_floor = Some(floor);
        self
    }

    pub fn with_ha(mut self, ha: Option<Arc<crate::ha::HaHandle>>) -> Self {
        self.ha = ha;
        self
    }

    /// The revision on trial, if its trial is live: the record names the newest revision every
    /// subscriber sees (a canary revision above it reaches one group only, so it does not end the
    /// trial). Any newer promoted revision retires it, so there is nothing to clear.
    ///
    /// Unlike [`Self::current_for_group`] this counts a scrubbed revision: a replica that replays
    /// the leader's scrubbed log must decide as the leader did when it had the plaintext.
    pub fn pending(&self) -> Result<Option<Pending>, StoreError> {
        let Some(raw) = self.pending.get(PENDING_KEY)? else {
            return Ok(None);
        };
        let newest = self.store.current_revision()?.unwrap_or(0);
        let live = (1..=newest).rev().find(|&rev| self.is_visible(rev, None));
        Ok(serde_json::from_slice::<Pending>(&raw)
            .ok()
            .filter(|p| Some(p.revision) == live))
    }

    /// The Raft-apply form of [`Self::confirm`] for the entry at log `index`: the deletion and
    /// the `applied_index` share one transaction. `Ok(true)` when `revision` was on trial.
    pub fn confirm_entry(&self, index: u64, revision: u64) -> Result<bool, StoreError> {
        let on_trial = self.pending()?.is_some_and(|p| p.revision == revision);
        let writes = if on_trial {
            vec![SiblingWrite {
                tree: &self.pending,
                key: PENDING_KEY.to_vec(),
                value: None,
            }]
        } else {
            Vec::new()
        };
        // Skipped (a replay): the trial was ended the first time, `on_trial` is already false.
        self.store.mark_applied_with(index, writes)?;
        self.redact_retired();
        Ok(on_trial)
    }

    /// Brings the revision `revision` replaced back as a new revision, if `revision` is on trial
    /// and still the newest promoted one, else `Ok(None)` (a confirm or a newer edit got there first).
    pub fn revert_trial(
        &self,
        revision: u64,
        actor: Option<&str>,
    ) -> Result<Option<u64>, StoreError> {
        let _lock = self
            .trial_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(bytes) = self.revert_bytes(revision)? else {
            return Ok(None);
        };
        let stage = stage_bytes(&Stage::promoted());
        // Based on the newest revision, canary or not: the revert lands above it.
        let latest = self.store.current_revision()?.unwrap_or(0);
        let new = match self.store.put_with_base(Some(latest), bytes, &|new| {
            self.stage_and_actor_writes(new, &stage, actor, None)
        }) {
            Ok(new) => new,
            Err(StoreError::StaleBase { .. }) => return Ok(None),
            Err(e) => return Err(e),
        };
        let _ = self.updates.send(new);
        self.redact_retired();
        Ok(Some(new))
    }

    /// The Raft-apply form of [`Self::revert_trial`] for the entry at log `index`: the check and
    /// the write are one step of the (single-threaded) apply. `Ok(None)`: nothing written.
    pub fn revert_entry(
        &self,
        index: u64,
        revision: u64,
        actor: Option<&str>,
    ) -> Result<Option<u64>, StoreError> {
        let Some(bytes) = self.revert_bytes(revision)? else {
            self.store.mark_applied(index)?;
            return Ok(None);
        };
        self.apply_entry(index, bytes, Stage::promoted(), actor, None)
    }

    /// The bytes to bring back, if `revision` is on trial (live: still the latest).
    fn revert_bytes(&self, revision: u64) -> Result<Option<RevisionBytes>, StoreError> {
        let Some(pending) = self.pending()?.filter(|p| p.revision == revision) else {
            return Ok(None);
        };
        let bytes = self.store.get(pending.trial.revert_to)?;
        if bytes.is_none() {
            tracing::error!(
                revert_to = pending.trial.revert_to,
                "the revision to revert to is gone"
            );
        }
        Ok(bytes)
    }

    /// Ends the trial of `revision` without a revert. `Ok(false)`: `revision` is not on trial.
    pub fn confirm(&self, revision: u64) -> Result<bool, StoreError> {
        let _lock = self
            .trial_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !self.pending()?.is_some_and(|p| p.revision == revision) {
            return Ok(false);
        }
        self.pending.remove(PENDING_KEY)?;
        self.pending.flush()?;
        self.redact_retired();
        Ok(true)
    }

    /// Persists `bytes` as a new, immediately-[`Stage::promoted`] revision
    /// and notifies subscribers — the one path
    /// [`crate::parent_client`]'s relay and [`crate::adopt`] use to land a
    /// revision, after each has done its own role check (a local submit
    /// must be rejected first; a parent relay is always allowed regardless
    /// of role). A relayed/adopted revision is always promoted: staging is
    /// an operator decision made at the point of *submission*, and neither
    /// caller here is a submission — a relay is replaying facts the parent
    /// tier already promoted (or not — see `crate::intent::relay`'s doc on
    /// canary not applying to intent); `adopt`'s seed is the parent's
    /// current (i.e. already-promoted) config.
    pub fn apply_revision(&self, bytes: RevisionBytes) -> Result<u64, StoreError> {
        self.apply_revision_with_stage(bytes, Stage::promoted())
    }

    /// [`apply_revision`] with an explicit [`Stage`] but no actor (a relay
    /// or `adopt` seed has no `X-Actor` to carry — it isn't a submission).
    pub fn apply_revision_with_stage(
        &self,
        bytes: RevisionBytes,
        stage: Stage,
    ) -> Result<u64, StoreError> {
        self.apply_revision_with_stage_and_actor(bytes, stage, None)
    }

    /// The general form the others wrap — used by `submit()` (this tier's
    /// own direct writes, `actor` from `X-Actor`) and by
    /// `crate::ha::state_machine` (a committed Raft entry, which already
    /// carries whatever stage/actor the original submission specified).
    #[allow(clippy::needless_pass_by_value)] // the stage is built inline by every caller
    pub fn apply_revision_with_stage_and_actor(
        &self,
        bytes: RevisionBytes,
        stage: Stage,
        actor: Option<&str>,
    ) -> Result<u64, StoreError> {
        self.apply_revision_if_current(None, bytes, stage, actor, None)
    }

    /// [`Self::apply_revision_with_stage_and_actor`] that only lands if the latest revision is
    /// `base` (`0` = none yet), else [`StoreError::StaleBase`]. The compare and the write are one
    /// store transaction, so two writers holding the same `base` cannot both win.
    #[allow(clippy::needless_pass_by_value)] // the stage is built inline by every caller
    pub fn apply_revision_if_current(
        &self,
        base: Option<u64>,
        bytes: RevisionBytes,
        stage: Stage,
        actor: Option<&str>,
        trial: Option<&Trial>,
    ) -> Result<u64, StoreError> {
        let stage_bytes = stage_bytes(&stage);
        let revision = self.store.put_with_base(base, bytes, &|revision| {
            self.stage_and_actor_writes(revision, &stage_bytes, actor, trial)
        })?;
        let _ = self.updates.send(revision);
        self.redact_retired();
        Ok(revision)
    }

    /// The revisions that keep their plaintext although a newer one is live: the fallback of a
    /// live trial, and the newest promoted revision of each declared config schema (a proxy that
    /// only parses an older schema starts on it, see [`Self::current_for_group`]). The next
    /// pass looks only at what is new above the watermark and at the persisted set from the last.
    fn retained_revisions(&self, live: u64) -> Result<Vec<u64>, StoreError> {
        let mut keep: Vec<u64> = self
            .pending()?
            .map(|p| p.trial.revert_to)
            .into_iter()
            .collect();
        let mut candidates = self.store.kept()?;
        candidates.extend(self.store.rewritten_below()?.max(1)..=live);
        candidates.sort_unstable();
        candidates.dedup();
        let mut schemas = std::collections::HashSet::new();
        for rev in candidates.into_iter().rev() {
            if !self.stage_of(rev).promoted {
                continue;
            }
            let Some(bytes) = self.store.get(rev)? else {
                continue;
            };
            // A scrubbed revision is no one's fallback, whatever schema it declares.
            let text = String::from_utf8_lossy(&bytes);
            if wayhouse_config::has_redacted_secret(&text) {
                continue;
            }
            if schemas.insert(wayhouse_config::version::declared_schema_version(&text)) {
                keep.push(rev);
            }
        }
        Ok(keep)
    }

    /// Strips the plaintext secrets out of every revision that can no longer be the live one:
    /// older than the newest revision promoted for everyone, and not [retained]. Runs in apply,
    /// so every replica does the same. A failure is logged, not returned: the write it follows
    /// has landed, and the next one retries from the watermark. Returns how many it scrubbed.
    ///
    /// [retained]: Self::retained_revisions
    pub fn redact_retired(&self) -> usize {
        let result = (|| -> Result<usize, StoreError> {
            let Some((live, _)) = self.current_for_group(None, None)? else {
                return Ok(0);
            };
            let keep = self.retained_revisions(live)?;
            self.store.rewrite_below(live, &keep, |bytes| {
                let text = std::str::from_utf8(bytes).ok()?;
                wayhouse_config::redact_secrets(text).map(String::into_bytes)
            })
        })();
        match result {
            Ok(0) => 0,
            Ok(n) => {
                tracing::info!(revisions = n, "redacted secrets in retired revisions");
                n
            }
            Err(e) => {
                tracing::error!(error = %e, "redacting retired revisions failed");
                0
            }
        }
    }

    /// The exact bytes of every config revision that still holds its plaintext on purpose: the
    /// live one and everything newer (a staged revision a group still waits for), and the retained
    /// older ones. Copies of any other revision, in the Raft log or a snapshot, are scrubbed
    /// (`ha::state_machine`). Matching is by bytes: a retired entry whose text equals a kept
    /// revision's stays whole too, which exposes nothing the kept revision does not.
    pub fn kept_bytes(&self) -> Result<Vec<Vec<u8>>, StoreError> {
        let Some((live, _)) = self.current_for_group(None, None)? else {
            return Ok(Vec::new());
        };
        let mut out: Vec<Vec<u8>> = self
            .store
            .revisions_after(live - 1)?
            .into_iter()
            .map(|(_, bytes)| bytes)
            .collect();
        for revision in self.retained_revisions(live)? {
            out.extend(self.store.get(revision)?);
        }
        Ok(out)
    }

    /// The record that puts `revision` on `trial`.
    fn pending_write(&self, revision: u64, trial: &Trial) -> SiblingWrite<'_> {
        SiblingWrite {
            tree: &self.pending,
            key: PENDING_KEY.to_vec(),
            value: Some(
                serde_json::to_vec(&Pending {
                    revision,
                    trial: trial.clone(),
                })
                .expect("Pending always serializes"),
            ),
        }
    }

    /// The sibling-tree entries that join a revision's transaction: its
    /// stage, its actor if known and the trial it starts, if any.
    fn stage_and_actor_writes<'a>(
        &'a self,
        revision: u64,
        stage_bytes: &[u8],
        actor: Option<&str>,
        trial: Option<&Trial>,
    ) -> Vec<SiblingWrite<'a>> {
        let mut writes = vec![SiblingWrite {
            tree: &self.stage,
            key: encode_rev(revision).to_vec(),
            value: Some(stage_bytes.to_vec()),
        }];
        if let Some(actor) = actor {
            writes.push(SiblingWrite {
                tree: &self.actors,
                key: encode_rev(revision).to_vec(),
                value: Some(actor.as_bytes().to_vec()),
            });
        }
        writes.extend(trial.map(|t| self.pending_write(revision, t)));
        writes
    }

    /// The Raft-apply form of [`Self::apply_revision_with_stage_and_actor`]:
    /// revision, `applied_index`, stage and actor all land in one `kv`
    /// transaction, and a step whose `index` this database has already
    /// absorbed (a replay after a crash lost `last_applied_log`) writes
    /// nothing. `Ok(None)` = already applied.
    #[allow(clippy::needless_pass_by_value)] // the stage is built inline by every caller
    pub fn apply_entry(
        &self,
        index: u64,
        bytes: RevisionBytes,
        stage: Stage,
        actor: Option<&str>,
        trial: Option<&Trial>,
    ) -> Result<Option<u64>, StoreError> {
        let stage_bytes = stage_bytes(&stage);
        let applied = self.store.put_applied_with(bytes, index, &|revision| {
            self.stage_and_actor_writes(revision, &stage_bytes, actor, trial)
        })?;
        match applied {
            Applied::Written(revision) => {
                let _ = self.updates.send(revision);
                self.redact_retired();
                Ok(Some(revision))
            }
            Applied::AlreadyApplied => Ok(None),
        }
    }

    /// Persists `bytes` as a promoted revision relayed from the parent's
    /// revision `parent_revision` and moves the relay cursor with it, in
    /// one transaction. `Ok(None)` when the cursor is already at or past
    /// `parent_revision` (a duplicate). The non-HA form of
    /// [`Self::apply_relayed_entry`].
    pub fn apply_relayed(
        &self,
        bytes: RevisionBytes,
        parent_revision: u64,
    ) -> Result<Option<u64>, StoreError> {
        if parent_revision <= self.relay.get()? {
            return Ok(None);
        }
        let stage_bytes = stage_bytes(&Stage::promoted());
        let revision = self.store.put_with(bytes, &|revision| {
            let mut writes = self.stage_and_actor_writes(revision, &stage_bytes, None, None);
            writes.push(self.relay.write(parent_revision));
            writes
        })?;
        let _ = self.updates.send(revision);
        self.redact_retired();
        Ok(Some(revision))
    }

    /// The Raft-apply form of [`Self::apply_relayed`] for the entry at log
    /// `index`. A duplicate (cursor already at or past `parent_revision`,
    /// e.g. a proposal of a deposed leader that lost the race to its
    /// successor's) only advances the applied index. `Ok(None)` = nothing
    /// written.
    pub fn apply_relayed_entry(
        &self,
        index: u64,
        bytes: RevisionBytes,
        parent_revision: u64,
    ) -> Result<Option<u64>, StoreError> {
        if parent_revision <= self.relay.get()? {
            self.store.mark_applied(index)?;
            return Ok(None);
        }
        let stage_bytes = stage_bytes(&Stage::promoted());
        let applied = self.store.put_applied_with(bytes, index, &|revision| {
            let mut writes = self.stage_and_actor_writes(revision, &stage_bytes, None, None);
            writes.push(self.relay.write(parent_revision));
            writes
        })?;
        match applied {
            Applied::Written(revision) => {
                let _ = self.updates.send(revision);
                self.redact_retired();
                Ok(Some(revision))
            }
            Applied::AlreadyApplied => Ok(None),
        }
    }

    /// Lands one revision relayed from the parent: written directly without
    /// HA, proposed through Raft with HA (this node must be the leader).
    pub async fn relay_revision(
        &self,
        bytes: RevisionBytes,
        parent_revision: u64,
    ) -> Result<(), crate::relay::RelayError> {
        match &self.ha {
            None => self.apply_relayed(bytes, parent_revision).map(drop)?,
            Some(ha) => {
                crate::relay::propose(
                    ha,
                    crate::ha::WriteRequest::RelayConfig {
                        bytes,
                        parent_revision,
                    },
                )
                .await?
            }
        }
        Ok(())
    }

    /// Whether this node should run the upward relay: always without HA,
    /// else only the Raft leader. Followers get the relayed revisions
    /// through the log.
    pub fn is_relay_leader(&self) -> bool {
        self.ha.as_ref().is_none_or(|h| h.is_leader())
    }

    /// The Raft-apply form of [`Self::promote_revision`] for the entry at
    /// log `index`: the stage flip and the `applied_index` share one
    /// transaction. `Ok(None)` = already applied (skipped); otherwise
    /// `Some(found)`, and `applied_index` advances even when the revision
    /// does not exist.
    pub fn promote_entry(
        &self,
        index: u64,
        revision: u64,
        trial: Option<&Trial>,
    ) -> Result<Option<bool>, StoreError> {
        let found = self.store.get(revision)?.is_some();
        let mut writes = Vec::new();
        if found {
            let mut stage = self.stage_of(revision);
            stage.promoted = true;
            writes.push(SiblingWrite {
                tree: &self.stage,
                key: encode_rev(revision).to_vec(),
                value: Some(stage_bytes(&stage)),
            });
            writes.extend(trial.map(|t| self.pending_write(revision, t)));
        }
        if !self.store.mark_applied_with(index, writes)? {
            return Ok(None);
        }
        if found {
            let _ = self.updates.send(revision);
            self.redact_retired();
        }
        Ok(Some(found))
    }

    /// Flips an existing revision's `promoted` to `true` in place — the one
    /// deliberate exception to "every change is a new revision" (see the
    /// module doc). `Ok(false)` if `revision` doesn't exist (the caller
    /// turns that into a `404`); never an error just for "already
    /// promoted" (promoting twice is a no-op, not a conflict).
    pub fn promote_revision(
        &self,
        revision: u64,
        trial: Option<&Trial>,
    ) -> Result<bool, StoreError> {
        if self.store.get(revision)?.is_none() {
            return Ok(false);
        }
        let mut stage = self.stage_of(revision);
        stage.promoted = true;
        if let Some(trial) = trial {
            // Before the stage flip: until the revision is promoted the record is not live, so a
            // crash between the two writes leaves nothing half-applied.
            let w = self.pending_write(revision, trial);
            self.pending
                .insert(w.key, w.value.expect("a pending write has a value"))?;
            self.pending.flush()?;
        }
        self.set_stage(revision, &stage)?;
        let _ = self.updates.send(revision);
        self.redact_retired();
        Ok(true)
    }

    /// `revision`'s current [`Stage`]. A missing, unreadable or undecodable
    /// entry is [`Stage::hidden`] (fail closed): hiding a revision is
    /// recoverable, leaking a canary fleet-wide is not.
    pub fn stage_of(&self, revision: u64) -> Stage {
        read_stage(&self.stage, revision)
    }

    fn set_stage(&self, revision: u64, stage: &Stage) -> Result<(), StoreError> {
        self.stage
            .insert(encode_rev(revision), stage_bytes(stage))?;
        self.stage.flush()?;
        Ok(())
    }

    /// `revision`'s submitter, if `X-Actor` named one at submission time —
    /// phase 12 slice 8's audit trail.
    pub fn actor_of(&self, revision: u64) -> Option<String> {
        self.actors
            .get(encode_rev(revision))
            .ok()
            .flatten()
            .map(|v| String::from_utf8_lossy(&v).into_owned())
    }

    /// Is `revision` visible to a subscriber reporting `group` (`None` =
    /// no canary group, the default / non-canary case)?
    pub fn is_visible(&self, revision: u64, group: Option<&str>) -> bool {
        self.stage_of(revision).visible_to(group)
    }

    /// "Current, for group `group`": the highest revision that's visible to
    /// it — `promoted`, or carrying `group` in its `canary_groups`. An
    /// `O(revisions)` backward scan from the top of the log, not an index —
    /// see the module doc / `docs/10`'s "Staged / canary rollout (design)"
    /// for why that's the right tradeoff at this scale.
    ///
    /// With `max_schema`, a revision that needs a newer config schema is passed over like an
    /// invisible one: the caller gets the newest revision it can parse (#202).
    pub fn current_for_group(
        &self,
        group: Option<&str>,
        max_schema: Option<u32>,
    ) -> Result<Option<(u64, RevisionBytes)>, StoreError> {
        let Some(mut rev) = self.store.current_revision()? else {
            return Ok(None);
        };
        loop {
            if self.is_visible(rev, group) {
                let bytes = self
                    .store
                    .get(rev)?
                    .expect("a revision number from current_revision/the scan always exists");
                let text = String::from_utf8_lossy(&bytes);
                let parseable = max_schema.is_none_or(|max| {
                    wayhouse_config::version::declared_schema_version(&text) <= max
                });
                // A scrubbed revision has lost its secrets: no one's current config.
                if parseable && !wayhouse_config::has_redacted_secret(&text) {
                    return Ok(Some((rev, bytes)));
                }
            }
            if rev == 1 {
                return Ok(None);
            }
            rev -= 1;
        }
    }
}

#[utoipa::path(
    get, path = "/openapi.json", tag = "Service",
    summary = "This API's OpenAPI document",
    description = "The OpenAPI 3.1 description of the controller API this build serves, for generating a client. It is built \
from the handlers' own annotations. It describes the routes with their parameters, bodies and statuses.",
    responses((status = 200, description = "The document.", body = serde_json::Value, content_type = "application/json"))
)]
async fn openapi_spec() -> Json<serde_json::Value> {
    Json(crate::openapi::openapi_json())
}

/// The OpenAPI paths of the config routes.
#[derive(utoipa::OpenApi)]
#[openapi(
    paths(
        submit_config, get_current_config, validate_config, config_schema, list_revisions,
        get_revision, diff_revision, rollback, promote, subscribe, get_pending, confirm_revision,
        revert_now, openapi_spec
    ),
    components(schemas(SubmitResponse, StaleBaseResponse)),
    tags(
        (name = "Config revisions", description = "Submit, read, diff, roll back and stage the config revisions every proxy follows."),
        (name = "Config trial", description = "A risky revision is held on trial and reverts unless it is confirmed."),
    ),
)]
pub(crate) struct ConfigDoc;

pub fn router(state: AppState) -> Router {
    // Only the proxies' subscribe stream is component-facing; the rest is for
    // operators and tools and is never gated on the protocol header.
    let component = wayhouse_http::protocol::gate(
        Router::new().route("/config/subscribe", get(subscribe)),
        "controller",
    );
    Router::new()
        .merge(component)
        .route("/config", post(submit_config).get(get_current_config))
        .route("/config/validate", post(validate_config))
        .route("/config/schema", get(config_schema))
        .route("/config/revisions", get(list_revisions))
        .route("/config/revisions/{revision}", get(get_revision))
        .route("/config/revisions/{revision}/diff", get(diff_revision))
        .route("/config/rollback/{revision}", post(rollback))
        .route("/config/promote/{revision}", post(promote))
        .route("/config/pending", get(get_pending))
        .route("/config/confirm/{revision}", post(confirm_revision))
        .route("/config/revert", post(revert_now))
        .route("/openapi.json", get(openapi_spec))
        .route_layer(middleware::from_fn_with_state(
            wayhouse_http::server::BearerAuth::maybe_rotating(state.auth_token.clone()),
            wayhouse_http::server::require_bearer,
        ))
        .with_state(state)
}

/// The revision a write produced or acted on.
#[derive(Serialize, utoipa::ToSchema)]
struct SubmitResponse {
    /// The revision number.
    #[schema(example = 7)]
    revision: u64,
}

#[derive(Serialize)]
struct ErrorResponse {
    error: String,
}

/// The `409` of a write whose `base` is not the latest revision.
#[derive(utoipa::ToSchema)]
#[allow(dead_code)] // documentation type: the real body is built inline in `store_error_response`
struct StaleBaseResponse {
    /// What went wrong, in one sentence.
    error: String,
    /// The revision that is current now.
    #[schema(example = 8)]
    current: u64,
}

/// What `POST /config/validate` answers for a valid document.
#[derive(utoipa::ToSchema)]
#[allow(dead_code)] // documentation type: the real body is built inline in `validate_config`
struct ValidateOk {
    /// Always `true`: a failure is a `422` instead.
    ok: bool,
    /// The `schema_version` of the document that was checked.
    #[schema(example = 4)]
    schema_version: u32,
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct SubmitParams {
    /// `canary` stages the revision for one group instead of promoting it. Absent promotes it now;
    /// any other value is a `400`.
    #[param(example = "canary")]
    stage: Option<String>,
    /// The canary group, 1 to 128 bytes. Required with `stage=canary`; one group per submission.
    #[param(example = "eu-west")]
    group: Option<String>,
    /// The revision your edit started from (`0` = none yet). `409` if the latest revision is
    /// another one, so a save cannot silently overwrite a newer edit.
    base: Option<u64>,
    /// Seconds to hold the new revision on trial, 10 to 600: unless it is confirmed
    /// (`POST /config/confirm/{revision}`) by then, the controller re-submits the previous
    /// revision. Absent: a 60 second window when the change could lock the operator out (see
    /// `risks` on `GET /config/pending`), none otherwise. `0`: none, whatever the change.
    confirm_within: Option<u64>,
}

/// What `submit` guards a write with.
#[derive(Clone, Copy)]
struct Guard {
    base: Option<u64>,
    window: Window,
}

/// Longest canary group name.
const MAX_GROUP_LEN: usize = 128;

/// `POST /config[?stage=canary&group=<name>]` — body is a raw YAML config
/// document, the same shape a proxy's `--config` file has. Validates, then
/// persists on success.
#[utoipa::path(
    post, path = "/config", tag = "Config revisions",
    summary = "Submit a new config revision",
    description = "The body is a raw YAML config document, the same shape a proxy's config file has. It is parsed and \
validated exactly as a proxy would on a reload; a document that fails never touches the store, so the previous \
revision stays current. On success the document becomes a new revision and every subscriber receives it.\n\n\
`stage=canary&group=<name>` stages the revision for one canary group instead: only instances that report that \
group see it until you promote it. `base` guards against overwriting an edit you have not seen. A change that \
could lock the operator out (the admin listener, its token or TLS, gossip) starts a trial automatically: unless \
the revision is confirmed in time, the controller re-submits the previous one. `confirm_within` sets or \
disables the window.\n\n\
A standby controller (slave tier) refuses writes with `403`. In an HA cluster a follower forwards the write to \
the leader and relays its answer.",
    params(SubmitParams),
    request_body(content = String, content_type = "text/yaml", description = "The config document."),
    responses(
        (status = 200, description = "Accepted. `revision` is the number the document now has.", body = SubmitResponse),
        (status = 400, description = "An unknown `stage`; `stage=canary` without a `group` of 1 to 128 bytes; `confirm_within` outside 10 to 600 seconds, on a canary revision, or with no previous revision to fall back to.", body = ErrorBody),
        (status = 403, description = "This controller is a slave tier and does not accept writes.", body = ErrorBody),
        (status = 409, description = "`base` is neither the latest revision nor the live one below a staged canary (the body carries `current`), or a confirm window needs every HA member to run a build that supports it.", body = StaleBaseResponse),
        (status = 422, description = "The document does not parse or validate, or its `schema_version` is newer than the oldest live proxy supports.", body = ErrorBody),
        (status = 503, description = "The proxy registry cannot be read to check the schema version.", body = ErrorBody),
    )
)]
async fn submit_config(
    State(state): State<AppState>,
    Query(params): Query<SubmitParams>,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
    headers: axum::http::HeaderMap,
    body: String,
) -> Response {
    let actor = actor_header(&headers);
    let forward = crate::ha::client::ForwardHeaders::from_headers(&headers);
    let stage = match params.stage.as_deref() {
        None => Stage::promoted(),
        Some("canary") => match params.group {
            Some(group) if !group.trim().is_empty() && group.trim().len() <= MAX_GROUP_LEN => {
                // Stored trimmed: a typo like " web" would stage a revision no
                // subscriber of group "web" ever sees.
                Stage::canary(group.trim().to_owned())
            }
            _ => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(ErrorResponse {
                        error: format!(
                        "stage=canary requires a non-empty group of at most {MAX_GROUP_LEN} bytes"
                    ),
                    }),
                )
                    .into_response()
            }
        },
        Some(other) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse {
                    error: format!("unknown stage {other:?}; expected \"canary\" or omitted"),
                }),
            )
                .into_response()
        }
    };
    let query_suffix = raw_query.map(|q| format!("?{q}")).unwrap_or_default();
    submit(
        &state,
        body,
        stage,
        &format!("/config{query_suffix}"),
        actor,
        &forward,
        Guard {
            base: params.base,
            window: Window::from_param(params.confirm_within),
        },
    )
    .await
}

/// The `X-Actor` header, if present — phase 12 slice 8's audit trail.
/// `wayhouse-ui` sets this on every write it proxies (the browser session's
/// username, if `--users-file` mode named one); a direct `curl` against
/// this controller's own token simply carries none, which is still valid
/// break-glass access, just a less specific audit entry.
fn actor_header(headers: &axum::http::HeaderMap) -> Option<String> {
    headers
        .get("X-Actor")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.chars().take(128).collect())
}

/// Validates `text` and persists it (at `stage`, attributed to `actor`) as
/// a new revision on success — shared by [`submit_config`] and [`rollback`]
/// (a rollback is just an immediately-promoted re-submission of an old
/// revision's bytes, never a rewrite of history). Rejects outright on a
/// `slave` tier (`docs/10` "never accepts a write directly") before even
/// parsing — a slave's only source of new revisions is
/// [`crate::parent_client`], which never calls this function.
/// `forward_path` is this write's own route + query string, forwarded
/// byte-for-byte (`forward`'s headers along with it) to the raft
/// leader if this replica isn't it (`crate::ha::client::propose_write`) —
/// irrelevant when HA is off.
async fn submit(
    state: &AppState,
    text: String,
    stage: Stage,
    forward_path: &str,
    actor: Option<String>,
    forward: &crate::ha::client::ForwardHeaders,
    guard: Guard,
) -> Response {
    let Guard { base, window } = guard;
    // Held through the store commit so an adoption cannot claim the slave role
    // between the role check and the commit (`crate::adopt`).
    let _gate = state.role.write_gate().await;
    if state.role.get() == Role::Slave {
        return slave_rejects_write();
    }

    let parsed = match check_document(state, &text, true).await {
        Ok(parsed) => parsed,
        Err(rejection) => return *rejection,
    };
    let trial = match plan_trial(state, &parsed, &stage, window) {
        Ok(trial) => trial,
        Err(rejection) => return *rejection,
    };

    if let (Some(ha), Some(_)) = (&state.ha, &trial) {
        if let Err(why) = confirm::check_support(ha).await {
            return (StatusCode::CONFLICT, Json(ErrorResponse { error: why })).into_response();
        }
    }

    if let Some(ha) = &state.ha {
        // Checked here, on the leader, before the proposal: the Raft log is unchanged, and a
        // follower skips it because its copy may lag — the leader it forwards to checks instead.
        // A write that lands between this check and the commit is not caught (no lock, only a
        // guard against overwriting an edit the caller has not seen).
        if let (Some(base), true) = (base, ha.is_leader()) {
            if let Err(e) = check_base(state, base) {
                return store_error_response(e);
            }
        }
        return crate::ha::client::propose_write(
            ha,
            crate::ha::WriteRequest::Config {
                bytes: text.clone().into_bytes(),
                stage,
                actor: actor.clone(),
                trial,
            },
            forward_path,
            text,
            forward,
            crate::ha::client::revision_response,
        )
        .await;
    }

    // The store compares again in its transaction, so a write that lands in between is refused.
    let base = match base.map(|base| check_base(state, base)).transpose() {
        Ok(base) => base,
        Err(e) => return store_error_response(e),
    };
    match state.apply_revision_if_current(
        base,
        text.into_bytes(),
        stage,
        actor.as_deref(),
        trial.as_ref(),
    ) {
        Ok(revision) => {
            tracing::info!(revision, ?actor, "accepted a new config revision");
            (StatusCode::OK, Json(SubmitResponse { revision })).into_response()
        }
        Err(e) => store_error_response(e),
    }
}

/// The trial `parsed` starts, if any, against the live revision (see [`confirm::plan`]). A
/// canary revision is never on trial: it reaches only the instances of one group, and the
/// previous revision still serves everyone else.
fn plan_trial(
    state: &AppState,
    parsed: &wayhouse_config::Config,
    stage: &Stage,
    window: Window,
) -> Result<Option<Trial>, Box<Response>> {
    let bad_request = |error: String| {
        Box::new((StatusCode::BAD_REQUEST, Json(ErrorResponse { error })).into_response())
    };
    if !stage.promoted {
        return match window {
            Window::Secs(_) => Err(bad_request(
                "confirm_within does not apply to a canary revision".into(),
            )),
            _ => Ok(None),
        };
    }
    plan_against_live(state, parsed, window)
}

/// The trial `parsed` starts when it replaces the revision every subscriber sees now.
fn plan_against_live(
    state: &AppState,
    parsed: &wayhouse_config::Config,
    window: Window,
) -> Result<Option<Trial>, Box<Response>> {
    let bad_request = |error: String| {
        Box::new((StatusCode::BAD_REQUEST, Json(ErrorResponse { error })).into_response())
    };
    let live = state
        .current_for_group(None, None)
        .map_err(|e| Box::new(store_error_response(e)))?;
    let live_cfg = live
        .as_ref()
        .and_then(|(_, bytes)| wayhouse_config::parse_str(&String::from_utf8_lossy(bytes)).ok());
    let fallback = live.as_ref().map(|(rev, _)| (*rev, live_cfg.as_ref()));
    confirm::plan(window, parsed, fallback, confirm::now_ms()).map_err(bad_request)
}

/// The revision on trial, if any.
#[derive(Serialize, utoipa::ToSchema)]
struct PendingResponse {
    /// The revision on trial, or `null`.
    pending: Option<PendingView>,
    /// The controller's clock, for a countdown that does not trust the browser's.
    now_ms: u64,
    /// The window applied when the diff is risky and the caller named none.
    auto_confirm_secs: u64,
    /// What counts as risky: `reasons` carry these ids. Each entry is `{"id": ..., "text": ...}`.
    #[schema(example = json!([{"id": "admin_listen", "text": "settings.admin.listen changed"}]))]
    risks: Vec<serde_json::Value>,
}

/// A revision on trial with the time left.
#[derive(Serialize, utoipa::ToSchema)]
struct PendingView {
    #[serde(flatten)]
    pending: Pending,
    /// Milliseconds until the deadline (`0` once it has passed and the revert is due).
    remaining_ms: u64,
}

/// `GET /config/pending` — the revision on trial, with the time left, so every operator's page
/// shows the same countdown.
#[utoipa::path(
    get, path = "/config/pending", tag = "Config trial",
    summary = "The revision on trial",
    description = "While a revision is on trial (a risky change, or one submitted with `confirm_within`) this reports it with \
the time left, so every operator's page shows the same countdown. `risks` lists what makes a change risky.",
    responses(
        (status = 200, description = "`pending` is `null` when nothing is on trial.", body = PendingResponse),
    )
)]
async fn get_pending(State(state): State<AppState>) -> Response {
    let now_ms = confirm::now_ms();
    match state.pending() {
        Ok(pending) => Json(PendingResponse {
            pending: pending.map(|pending| PendingView {
                remaining_ms: pending.trial.deadline_ms.saturating_sub(now_ms),
                pending,
            }),
            now_ms,
            auto_confirm_secs: confirm::AUTO_CONFIRM_SECS,
            risks: confirm::RISKS
                .iter()
                .map(|(id, text)| serde_json::json!({"id": id, "text": text}))
                .collect(),
        })
        .into_response(),
        Err(e) => store_error_response(e),
    }
}

fn not_on_trial(revision: Option<u64>) -> Response {
    let what = revision.map_or("no revision".to_string(), |r| format!("revision {r}"));
    (
        StatusCode::CONFLICT,
        Json(ErrorResponse {
            error: format!("{what} is on trial"),
        }),
    )
        .into_response()
}

/// `POST /config/confirm/{revision}` — keeps the revision on trial. `409` when it is not (it was
/// confirmed, reverted or replaced).
#[utoipa::path(
    post, path = "/config/confirm/{revision}", tag = "Config trial",
    summary = "Keep the revision on trial",
    description = "Ends the trial in favour of the new revision, which stays as it is.",
    params(("revision" = u64, Path, description = "The revision on trial.", example = 5)),
    responses(
        (status = 200, description = "Confirmed.", body = SubmitResponse),
        (status = 409, description = "That revision is not on trial: it was confirmed, reverted or replaced; or an HA member runs a build that cannot decode trials.", body = ErrorBody),
    )
)]
async fn confirm_revision(
    State(state): State<AppState>,
    Path(revision): Path<u64>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Some(ha) = &state.ha {
        // Checked on this replica first so a stale click answers at once; the entry applies the
        // same test again, on every replica.
        match state.pending() {
            Ok(Some(p)) if p.revision == revision => {}
            Ok(_) if ha.is_leader() => return not_on_trial(Some(revision)),
            Ok(_) => {} // a follower's copy may lag: the leader it forwards to decides
            Err(e) => return store_error_response(e),
        }
        if let Err(why) = confirm::check_decoders(ha).await {
            return (StatusCode::CONFLICT, Json(ErrorResponse { error: why })).into_response();
        }
        return crate::ha::client::propose_write(
            ha,
            crate::ha::WriteRequest::ConfirmConfig { revision },
            &format!("/config/confirm/{revision}"),
            String::new(),
            &crate::ha::client::ForwardHeaders::from_headers(&headers),
            |resp| match resp {
                crate::ha::WriteResponse::Revision(Some(revision)) => {
                    (StatusCode::OK, Json(SubmitResponse { revision })).into_response()
                }
                _ => not_on_trial(Some(revision)),
            },
        )
        .await;
    }
    match state.confirm(revision) {
        Ok(true) => {
            tracing::info!(revision, "confirmed a config revision");
            (StatusCode::OK, Json(SubmitResponse { revision })).into_response()
        }
        Ok(false) => not_on_trial(Some(revision)),
        Err(e) => store_error_response(e),
    }
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct RevertParams {
    /// Revert only this revision's trial. A request forwarded to the leader carries it, so a
    /// trial that started meanwhile is not reverted by a decision about an older one.
    revision: Option<u64>,
}

/// `POST /config/revert[?revision=N]` — ends the trial now by bringing the previous revision
/// back as a new one. `409` when nothing (or not `N`) is on trial.
#[utoipa::path(
    post, path = "/config/revert", tag = "Config trial",
    summary = "End the trial now by reverting",
    description = "Brings back the revision the one on trial replaced, as a new revision. With `revision` it reverts only that \
revision's trial, so a decision about an older trial cannot undo a newer one.",
    params(RevertParams),
    responses(
        (status = 200, description = "Reverted. `revision` is the new revision, a copy of the earlier one.", body = SubmitResponse),
        (status = 403, description = "This controller is a slave tier and does not accept writes.", body = ErrorBody),
        (status = 409, description = "Nothing (or not that revision) is on trial.", body = ErrorBody),
    )
)]
async fn revert_now(
    State(state): State<AppState>,
    Query(params): Query<RevertParams>,
    headers: axum::http::HeaderMap,
) -> Response {
    let revision = match (params.revision, state.pending()) {
        (Some(revision), _) => revision,
        (None, Ok(Some(pending))) => pending.revision,
        (None, Ok(None)) => return not_on_trial(None),
        (None, Err(e)) => return store_error_response(e),
    };
    revert(
        &state,
        revision,
        actor_header(&headers),
        &crate::ha::client::ForwardHeaders::from_headers(&headers),
    )
    .await
}

/// Brings the revision `revision` replaced back as a new revision, if `revision` is still on
/// trial and still the latest when the write applies: the check and the write are one step
/// (under the lock without HA, in the Raft apply with it), so a confirm or a newer edit that got
/// there first wins and this answers `409`.
async fn revert(
    state: &AppState,
    revision: u64,
    actor: Option<String>,
    forward: &crate::ha::client::ForwardHeaders,
) -> Response {
    let _gate = state.role.write_gate().await;
    if state.role.get() == Role::Slave {
        return slave_rejects_write();
    }
    let resp = if let Some(ha) = &state.ha {
        if let Err(why) = confirm::check_decoders(ha).await {
            return (StatusCode::CONFLICT, Json(ErrorResponse { error: why })).into_response();
        }
        crate::ha::client::propose_write(
            ha,
            crate::ha::WriteRequest::RevertConfig {
                revision,
                actor: actor.clone(),
            },
            &format!("/config/revert?revision={revision}"),
            String::new(),
            forward,
            |resp| match resp {
                crate::ha::WriteResponse::Revision(Some(new)) => {
                    (StatusCode::OK, Json(SubmitResponse { revision: new })).into_response()
                }
                _ => not_on_trial(Some(revision)),
            },
        )
        .await
    } else {
        match state.revert_trial(revision, actor.as_deref()) {
            Ok(Some(new)) => {
                (StatusCode::OK, Json(SubmitResponse { revision: new })).into_response()
            }
            Ok(None) => not_on_trial(Some(revision)),
            Err(e) => store_error_response(e),
        }
    };
    if resp.status().is_success() {
        tracing::warn!(reverted = revision, ?actor, "reverted a config revision");
    }
    resp
}

/// Reverts the revision on trial if its deadline has passed at `now_ms`. `true` when it reverted.
/// Run by the leader (or the only controller) on a timer, see [`confirm_loop`].
pub async fn revert_expired(state: &AppState, now_ms: u64) -> bool {
    let pending = match state.pending() {
        Ok(Some(p)) if now_ms >= p.trial.deadline_ms => p,
        Ok(_) => return false,
        Err(e) => {
            tracing::error!(error = %e, "cannot read the config trial");
            return false;
        }
    };
    let resp = revert(
        state,
        pending.revision,
        Some("auto-revert".into()),
        &crate::ha::client::ForwardHeaders::default(),
    )
    .await;
    if !resp.status().is_success() {
        // A confirm or a newer edit got there first (409) is fine; anything else leaves the
        // operator's lock-out in place, so say so.
        tracing::warn!(
            revision = pending.revision,
            status = %resp.status(),
            "could not revert an unconfirmed config revision"
        );
    }
    resp.status().is_success()
}

/// Reverts unconfirmed trials once a second. Only the leader acts (every replica has the record
/// from the log, so a new leader picks up a window the old one opened); a restart resumes from
/// the stored deadline.
pub async fn confirm_loop(state: AppState) {
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        if state.is_relay_leader() {
            revert_expired(&state, confirm::now_ms()).await;
        }
    }
}

/// The latest revision, if an edit of revision `base` (`0` = none yet) overwrites nothing its
/// author has not seen, else `Err(StaleBase)`. That is the latest revision itself, or the live one
/// while only canaries are staged above it: `GET /config` answers with the live one, so a client
/// cannot name the canary.
fn check_base(state: &AppState, base: u64) -> Result<u64, StoreError> {
    let latest = state.store.current_revision()?.unwrap_or(0);
    let live = state
        .current_for_group(None, None)?
        .map_or(0, |(rev, _)| rev);
    if base == latest || base == live {
        Ok(latest)
    } else {
        Err(StoreError::StaleBase { current: latest })
    }
}

/// Parses `text` and applies the schema-floor gate — everything a submission must pass before it
/// is stored, shared by [`submit`] and [`validate_config`] so the two cannot disagree.
///
/// A rejected submission logs at `warn`; a rejected validation (an editor may check on every
/// keystroke) only at `debug`.
async fn check_document(
    state: &AppState,
    text: &str,
    submission: bool,
) -> Result<wayhouse_config::Config, Box<Response>> {
    // Parsing is CPU-bound and grows with the document; keep it off the async workers (Raft
    // heartbeats share them).
    let owned = text.to_owned();
    let parsed = tokio::task::spawn_blocking(move || {
        wayhouse_config::parse_str(&owned).and_then(|c| c.check_secret_strength().map(|()| c))
    })
    .await
    .unwrap_or_else(|e| {
        Err(wayhouse_config::ConfigError::Invalid(format!(
            "validation aborted: {e}"
        )))
    })
    .map_err(|e| {
        if submission {
            tracing::warn!(error = %e, "rejected an invalid config submission");
        } else {
            tracing::debug!(error = %e, "config validation failed");
        }
        Box::new(
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(ErrorResponse {
                    error: e.to_string(),
                }),
            )
                .into_response(),
        )
    })?;
    match schema_floor_rejection(state, &parsed) {
        Some(rejection) => Err(Box::new(rejection)),
        None => Ok(parsed),
    }
}

/// `GET /config/schema` — the JSON Schema of a config document (static, built into the binary).
#[utoipa::path(
    get, path = "/config/schema", tag = "Config revisions",
    summary = "The JSON Schema of a config document",
    description = "Static, built into the binary. The highest `schema_version` this build accepts is in the \
`X-Config-Schema-Version` header.",
    responses(
        (status = 200, description = "The JSON Schema.", body = serde_json::Value, content_type = "application/json",
            headers(("X-Config-Schema-Version" = String, description = "The highest config schema version this build accepts."))),
    )
)]
async fn config_schema() -> Response {
    (
        [
            ("Content-Type", "application/json".to_string()),
            (
                "X-Config-Schema-Version",
                wayhouse_config::version::CONFIG_SCHEMA_VERSION.to_string(),
            ),
        ],
        wayhouse_config::CONFIG_JSON_SCHEMA,
    )
        .into_response()
}

/// `POST /config/validate` — body is a raw YAML config document. Runs the same checks as a
/// submission and stores nothing, so it is read-only: no role gate, no Raft, fine on a slave or a
/// follower.
#[utoipa::path(
    post, path = "/config/validate", tag = "Config revisions",
    summary = "Validate a config without storing it",
    description = "Runs every check a submission runs, including the schema-version check against the live proxies, and \
stores nothing. It is read-only, so it works on a slave or an HA follower.",
    request_body(content = String, content_type = "text/yaml", description = "The config document."),
    responses(
        (status = 200, description = "The document is valid.", body = ValidateOk),
        (status = 422, description = "The document does not parse or validate, or needs a newer schema than the oldest live proxy supports.", body = ErrorBody),
        (status = 503, description = "The proxy registry cannot be read to check the schema version.", body = ErrorBody),
    )
)]
async fn validate_config(State(state): State<AppState>, body: String) -> Response {
    match check_document(&state, &body, false).await {
        Ok(cfg) => Json(serde_json::json!({"ok": true, "schema_version": cfg.schema_version}))
            .into_response(),
        Err(rejection) => *rejection,
    }
}

/// `422` when `cfg` needs a newer config schema than the oldest live proxy
/// understands (`schema_floor`). A document that declares no `schema_version`
/// needs nothing and always passes: a proxy that predates the field parses it.
fn schema_floor_rejection(state: &AppState, cfg: &wayhouse_config::Config) -> Option<Response> {
    let floor = match state.schema_floor.as_ref().map(|f| f()) {
        None | Some(Ok(None)) => return None,
        Some(Ok(Some(floor))) => floor,
        Some(Err(e)) => {
            tracing::error!(error = %e, "cannot read the proxy registry for the config schema gate");
            return Some(
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(ErrorResponse {
                        error: "cannot check the config schema against the live proxies: the registry is unreadable".into(),
                    }),
                )
                    .into_response(),
            );
        }
    };
    let needed = if cfg.schema_declared {
        cfg.schema_version
    } else {
        0
    };
    if needed <= floor {
        return None;
    }
    let error = format!(
        "config schema_version {needed} is newer than the oldest live proxy supports (max {floor}): upgrade the proxies first"
    );
    tracing::warn!(%error, "rejected a config submission");
    Some(
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(ErrorResponse { error }),
        )
            .into_response(),
    )
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct PromoteParams {
    /// Seconds to hold the promoted revision on trial, 10 to 600, as on `POST /config`. Absent: a
    /// 60 second window when promoting could lock the operator out, none otherwise. `0`: none.
    confirm_within: Option<u64>,
}

/// The trial promoting `revision` starts, if any: none for a revision that is missing, already
/// promoted or hidden behind a newer promoted one (nothing changes for any subscriber), else
/// [`plan_against_live`] on its stored document.
fn plan_promote_trial(
    state: &AppState,
    revision: u64,
    window: Window,
) -> Result<Option<Trial>, Box<Response>> {
    let store_err = |e| Box::new(store_error_response(e));
    let Some(bytes) = state.store.get(revision).map_err(store_err)? else {
        return Ok(None);
    };
    let live_rev = state
        .current_for_group(None, None)
        .map_err(store_err)?
        .map_or(0, |(rev, _)| rev);
    if state.stage_of(revision).promoted || live_rev > revision {
        return Ok(None);
    }
    match wayhouse_config::parse_str(&String::from_utf8_lossy(&bytes)) {
        Ok(parsed) => plan_against_live(state, &parsed, window),
        Err(_) => Ok(None), // a stored document that no longer parses cannot be risk-checked
    }
}

/// `POST /config/promote/{revision}` — flips a previously-staged revision's
/// `Stage::promoted` to `true` (see the module doc). `404` if the revision
/// never existed; promoting an already-promoted revision is a harmless
/// no-op, not a conflict.
#[utoipa::path(
    post, path = "/config/promote/{revision}", tag = "Config revisions",
    summary = "Promote a staged revision",
    description = "Makes a revision staged with `stage=canary` visible to everyone. It is the one change that does not create \
a revision: it flips the visibility of an existing one. Promoting an already promoted revision is a no-op. It can \
start a confirm trial like a submission does.",
    params(("revision" = u64, Path, description = "The staged revision.", example = 4), PromoteParams),
    responses(
        (status = 200, description = "Promoted (or already promoted).", body = SubmitResponse),
        (status = 400, description = "`confirm_within` is out of range or has no previous revision to fall back to.", body = ErrorBody),
        (status = 403, description = "This controller is a slave tier and does not accept writes.", body = ErrorBody),
        (status = 404, description = "No such revision.", body = ErrorBody),
        (status = 409, description = "A confirm window needs every HA member to run a build that supports it.", body = ErrorBody),
        (status = 422, description = "The revision needs a newer config schema than the oldest live proxy supports, or its stored document no longer parses.", body = ErrorBody),
    )
)]
async fn promote(
    State(state): State<AppState>,
    Path(revision): Path<u64>,
    Query(params): Query<PromoteParams>,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
    headers: axum::http::HeaderMap,
) -> Response {
    let _gate = state.role.write_gate().await;
    if state.role.get() == Role::Slave {
        return slave_rejects_write();
    }

    // A proxy that predates the revision's schema may have registered since it
    // was staged: promoting it would hand that proxy a document it rejects. With
    // a gate configured, a stored revision that cannot be read or parsed fails
    // the promote rather than skipping the check. A revision that does not exist
    // falls through to the 404 below.
    if state.schema_floor.is_some() {
        match state.store.get(revision) {
            Ok(Some(bytes)) => match wayhouse_config::parse_str(&String::from_utf8_lossy(&bytes)) {
                Ok(cfg) => {
                    if let Some(rejection) = schema_floor_rejection(&state, &cfg) {
                        return rejection;
                    }
                }
                Err(e) => {
                    return (
                        StatusCode::UNPROCESSABLE_ENTITY,
                        Json(ErrorResponse {
                            error: format!(
                                "cannot check the config schema of revision {revision}: \
                                     the stored document does not parse: {e}"
                            ),
                        }),
                    )
                        .into_response();
                }
            },
            Ok(None) => {}
            Err(e) => return store_error_response(e),
        }
    }

    // A promote reaches the whole fleet at once, so it gets the same lockout check and
    // confirm-and-revert window as a plain submission.
    let trial =
        match plan_promote_trial(&state, revision, Window::from_param(params.confirm_within)) {
            Ok(trial) => trial,
            Err(rejection) => return *rejection,
        };

    if let Some(ha) = &state.ha {
        if trial.is_some() {
            if let Err(why) = confirm::check_support(ha).await {
                return (StatusCode::CONFLICT, Json(ErrorResponse { error: why })).into_response();
            }
        }
        let request = match trial {
            Some(trial) => crate::ha::WriteRequest::PromoteTrial { revision, trial },
            None => crate::ha::WriteRequest::Promote(revision),
        };
        let query = raw_query.map(|q| format!("?{q}")).unwrap_or_default();
        return crate::ha::client::propose_write(
            ha,
            request,
            &format!("/config/promote/{revision}{query}"),
            String::new(),
            &crate::ha::client::ForwardHeaders::from_headers(&headers),
            crate::ha::client::revision_response,
        )
        .await;
    }

    match state.promote_revision(revision, trial.as_ref()) {
        Ok(true) => {
            tracing::info!(revision, "promoted a config revision");
            (StatusCode::OK, Json(SubmitResponse { revision })).into_response()
        }
        Ok(false) => revision_not_found(revision),
        Err(e) => store_error_response(e),
    }
}

fn slave_rejects_write() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(ErrorResponse {
            error: "this controller is a slave tier and does not accept writes directly; \
                    submit to the root controller instead"
                .into(),
        }),
    )
        .into_response()
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct GetConfigParams {
    /// The caller's canary group. Absent means no group: only promoted revisions are visible.
    group: Option<String>,
    /// The newest config `schema_version` the caller parses: the answer is the newest visible
    /// revision that needs no more. Absent means no limit.
    max_schema: Option<u32>,
    /// Scrub the inline secrets from the text (`settings.admin.auth_token`, `settings.gossip.psk`).
    #[serde(default)]
    redact: bool,
}

/// `GET /config[?group=<name>][&max_schema=<n>]` — the current revision *visible to `group`*
/// (see [`AppState::current_for_group`]), or `404` before anything visible
/// to it has ever landed.
#[utoipa::path(
    get, path = "/config", tag = "Config revisions",
    summary = "Read the current config",
    description = "The newest revision visible to `group` (a revision staged for a canary group is visible only to that \
group), as raw YAML. The revision number is in the `X-Config-Revision` header. A revision whose secrets were \
scrubbed after it was replaced is never returned as current.",
    params(GetConfigParams),
    responses(
        (status = 200, description = "The YAML document.", body = String, content_type = "text/plain",
            headers(("X-Config-Revision" = String, description = "The revision number."))),
        (status = 404, description = "Nothing visible to this group has been submitted yet.", body = ErrorBody),
    )
)]
async fn get_current_config(
    State(state): State<AppState>,
    Query(params): Query<GetConfigParams>,
) -> Response {
    match state.current_for_group(params.group.as_deref(), params.max_schema) {
        Ok(Some((revision, bytes))) => {
            let text = scrubbed(&bytes, params.redact);
            (
                StatusCode::OK,
                [("X-Config-Revision", revision.to_string())],
                text,
            )
                .into_response()
        }
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse {
                error: "no config has been submitted yet".into(),
            }),
        )
            .into_response(),
        Err(e) => store_error_response(e),
    }
}

/// One entry of the revision list.
#[derive(Serialize, utoipa::ToSchema)]
struct RevisionSummary {
    /// The revision number.
    #[schema(example = 7)]
    revision: u64,
    /// Size of the YAML document in bytes.
    #[schema(example = 2048)]
    size_bytes: usize,
    /// Whether this is the newest revision, promoted or not.
    current: bool,
    /// Whether every subscriber sees it (`false` while it is staged for canary groups only).
    promoted: bool,
    /// The canary groups the revision was staged for (empty once promoted, or for a plain submission).
    canary_groups: Vec<String>,
    /// Who submitted it, if the `X-Actor` header named someone (the console sets it to the user).
    actor: Option<String>,
}

/// `GET /config/revisions` — every revision, oldest first, with its size,
/// whether it's the current (highest-numbered, regardless of promotion)
/// one, and its rollout stage. Reuses `revisions_after(0)` rather than
/// adding a store method that keeps only lengths — revisions are YAML config
/// text (KB-sized), and this is a control-plane, human-paced call, not
/// something worth a dedicated storage path.
#[utoipa::path(
    get, path = "/config/revisions", tag = "Config revisions",
    summary = "List every revision",
    description = "Oldest first, with each revision's size, whether it is the newest one, its rollout stage and who \
submitted it. Revisions are never deleted, so the list only grows.",
    responses(
        (status = 200, description = "The revisions.", body = Vec<RevisionSummary>),
    )
)]
async fn list_revisions(State(state): State<AppState>) -> Response {
    let current = match state.store.current_revision() {
        Ok(c) => c,
        Err(e) => return store_error_response(e),
    };
    match state.store.revisions_after(0) {
        Ok(revisions) => {
            let summaries: Vec<RevisionSummary> = revisions
                .into_iter()
                .map(|(revision, bytes)| {
                    let stage = state.stage_of(revision);
                    RevisionSummary {
                        revision,
                        size_bytes: bytes.len(),
                        current: Some(revision) == current,
                        promoted: stage.promoted,
                        canary_groups: stage.canary_groups,
                        actor: state.actor_of(revision),
                    }
                })
                .collect();
            (StatusCode::OK, Json(summaries)).into_response()
        }
        Err(e) => store_error_response(e),
    }
}

/// `GET /config/revisions/{revision}` — one past revision's raw text (the
/// same shape `GET /config` returns for the current one), `404` if it never
/// existed.
#[utoipa::path(
    get, path = "/config/revisions/{revision}", tag = "Config revisions",
    summary = "Read one revision",
    description = "The raw YAML of a past or current revision.",
    params(("revision" = u64, Path, description = "The revision number.", example = 3), RedactParam),
    responses(
        (status = 200, description = "The YAML document.", body = String, content_type = "text/plain"),
        (status = 404, description = "No such revision.", body = ErrorBody),
    )
)]
async fn get_revision(
    State(state): State<AppState>,
    Path(revision): Path<u64>,
    Query(params): Query<RedactParam>,
) -> Response {
    match state.store.get(revision) {
        Ok(Some(bytes)) => (StatusCode::OK, scrubbed(&bytes, params.redact)).into_response(),
        Ok(None) => revision_not_found(revision),
        Err(e) => store_error_response(e),
    }
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct RedactParam {
    /// Scrub the inline secrets from the text (`settings.admin.auth_token`, `settings.gossip.psk`).
    #[serde(default)]
    redact: bool,
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct DiffParams {
    /// The revision to compare with. Default: the newest revision.
    against: Option<u64>,
    /// Diff the text with its inline secrets scrubbed (`settings.admin.auth_token`,
    /// `settings.gossip.psk`).
    #[serde(default)]
    redact: bool,
}

/// The text of a stored config; with `redact`, its inline secrets (`settings.admin.auth_token`,
/// `settings.gossip.psk`) are replaced, for a reader who must not learn them.
fn scrubbed(bytes: &[u8], redact: bool) -> String {
    let text = String::from_utf8_lossy(bytes).into_owned();
    if redact {
        match wayhouse_config::redact(&text) {
            wayhouse_config::Redaction::Clean => text,
            wayhouse_config::Redaction::Scrubbed(out) => out,
            // The redactor could not look inside it, so nothing of it goes out.
            wayhouse_config::Redaction::Unreadable => {
                "# this revision cannot be read as a config, so it is not shown\n".to_owned()
            }
        }
    } else {
        text
    }
}

/// `GET /config/revisions/{revision}/diff[?against=<revision>]` — a
/// line-level diff (`similar::TextDiff`) between `revision` and `against`
/// (default: current), rendered as plain text with `+`/`-`/` ` line prefixes.
#[utoipa::path(
    get, path = "/config/revisions/{revision}/diff", tag = "Config revisions",
    summary = "Diff two revisions",
    description = "A line diff, as plain text with `+`, `-` and space prefixes, from `revision` to `against` (default: the \
newest revision). The first two lines name the revisions.",
    params(("revision" = u64, Path, description = "The older revision.", example = 3), DiffParams),
    responses(
        (status = 200, description = "The diff.", body = String, content_type = "text/plain",
            example = "--- revision 3\n+++ revision 5\n listeners:\n-  - name: game\n+  - name: game-eu\n"),
        (status = 404, description = "A named revision does not exist, or there is no current config to diff against.", body = ErrorBody),
    )
)]
async fn diff_revision(
    State(state): State<AppState>,
    Path(revision): Path<u64>,
    Query(params): Query<DiffParams>,
) -> Response {
    let old = match state.store.get(revision) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return revision_not_found(revision),
        Err(e) => return store_error_response(e),
    };

    let (against, new) = match params.against {
        Some(rev) => match state.store.get(rev) {
            Ok(Some(bytes)) => (rev, bytes),
            Ok(None) => return revision_not_found(rev),
            Err(e) => return store_error_response(e),
        },
        None => match state.store.current() {
            Ok(Some((rev, bytes))) => (rev, bytes),
            Ok(None) => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(ErrorResponse {
                        error: "no current config to diff against".into(),
                    }),
                )
                    .into_response()
            }
            Err(e) => return store_error_response(e),
        },
    };

    let (old_text, new_text) = (scrubbed(&old, params.redact), scrubbed(&new, params.redact));
    let diff = similar::TextDiff::from_lines(&old_text, &new_text);
    let mut out = format!("--- revision {revision}\n+++ revision {against}\n");
    for change in diff.iter_all_changes() {
        let sign = match change.tag() {
            similar::ChangeTag::Delete => '-',
            similar::ChangeTag::Insert => '+',
            similar::ChangeTag::Equal => ' ',
        };
        out.push(sign);
        out.push_str(change.as_str().unwrap_or(""));
    }
    (StatusCode::OK, out).into_response()
}

/// `POST /config/rollback/{revision}` — re-submits an old revision's exact
/// bytes as a brand-new one (see the module doc: this never rewrites
/// history). Same response shape as `POST /config`.
#[utoipa::path(
    post, path = "/config/rollback/{revision}", tag = "Config revisions",
    summary = "Roll back to a revision",
    description = "Re-submits an old revision's exact bytes as a new revision. History is never rewritten: subscribers see \
an ordinary new revision. It passes through the same checks and trial rules as `POST /config`. A revision whose \
secrets were scrubbed once it was replaced cannot be rolled back to.",
    params(("revision" = u64, Path, description = "The revision to bring back.", example = 3)),
    responses(
        (status = 200, description = "Accepted. `revision` is the new revision number.", body = SubmitResponse),
        (status = 403, description = "This controller is a slave tier and does not accept writes.", body = ErrorBody),
        (status = 404, description = "No such revision.", body = ErrorBody),
        (status = 409, description = "The revision's secrets were redacted; submit the config again with the secret instead.", body = ErrorBody),
        (status = 422, description = "The stored document no longer validates, or needs a newer schema than the oldest live proxy supports.", body = ErrorBody),
    )
)]
async fn rollback(
    State(state): State<AppState>,
    Path(revision): Path<u64>,
    headers: axum::http::HeaderMap,
) -> Response {
    match state.store.get(revision) {
        Ok(Some(bytes)) => {
            let text = String::from_utf8_lossy(&bytes).into_owned();
            if wayhouse_config::has_redacted_secret(&text) {
                return (
                    StatusCode::CONFLICT,
                    Json(ErrorResponse {
                        error: format!(
                            "revision {revision} had its secrets redacted once it was replaced; \
                             submit the config with the secret again instead of rolling back"
                        ),
                    }),
                )
                    .into_response();
            }
            // A rollback is always immediately promoted — it's presumably
            // urgent, never something to stage (see the module doc).
            let resp = submit(
                &state,
                text,
                Stage::promoted(),
                "/config",
                actor_header(&headers),
                &crate::ha::client::ForwardHeaders::from_headers(&headers),
                Guard {
                    base: None,
                    window: Window::Auto,
                },
            )
            .await;
            tracing::info!(from_revision = revision, "rolled back");
            resp
        }
        Ok(None) => revision_not_found(revision),
        Err(e) => store_error_response(e),
    }
}

fn revision_not_found(revision: u64) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(ErrorResponse {
            error: format!("no revision {revision}"),
        }),
    )
        .into_response()
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct SubscribeParams {
    /// Send only revisions after this one (default `0`: everything visible).
    since: Option<u64>,
    /// This subscriber's canary group. Absent means only promoted revisions are sent.
    group: Option<String>,
    /// The newest config `schema_version` this subscriber understands; absent means `1`.
    /// Revisions that need more are not sent.
    max_schema: Option<u32>,
}

/// `GET /config/subscribe?since=<revision>[&group=<name>]` — see the module
/// doc. Spawns [`subscribe_worker`] to do the actual catch-up + tail work
/// and turns its output into SSE `Event`s; the split keeps the worker's
/// logic (the part worth testing) free of any HTTP/SSE framing.
#[utoipa::path(
    get, path = "/config/subscribe", tag = "Config revisions",
    summary = "Stream revisions (server-sent events)",
    description = "A long-lived stream of server-sent events that proxies use to follow the config. It first sends every visible \
revision after `since`, then each new one as it is accepted. Each event's data is a JSON object \
`{\"revision\": 7, \"config\": \"<the YAML>\"}`. A slow reader is replayed from the store, so nothing is lost. A \
revision is skipped when it needs a newer schema than `max_schema` or has had its secrets scrubbed. At most 1024 \
streams are served at once; one more gets `503` with `Retry-After: 5`. A reverse proxy in front of it must not buffer. \
This route is gated on the `x-wayhouse-protocol` header: an other-major caller gets `426`.",
    params(SubscribeParams),
    responses(
        (status = 200, description = "The event stream.", body = String, content_type = "text/event-stream",
            example = "data: {\"revision\":7,\"config\":\"schema_version: 4\\n...\"}\n\n"),
        (status = 426, description = "The caller speaks an incompatible protocol major.", body = ErrorBody),
        (status = 503, description = "Too many subscribers.", body = ErrorBody),
    )
)]
async fn subscribe(
    State(state): State<AppState>,
    Query(params): Query<SubscribeParams>,
) -> Response {
    let Ok(permit) = state.subscribers.clone().try_acquire_owned() else {
        tracing::warn!(
            max = MAX_SUBSCRIBERS,
            "config subscriber cap reached; refusing a stream"
        );
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [(axum::http::header::RETRY_AFTER, "5")],
            Json(ErrorResponse {
                error: "too many config subscribers; retry shortly".into(),
            }),
        )
            .into_response();
    };
    let (tx, rx) = mpsc::channel(16);
    let updates = state.updates.subscribe();
    tokio::spawn(async move {
        let _permit = permit;
        subscribe_worker(
            state.store,
            state.stage,
            params.group,
            params.max_schema.unwrap_or(1),
            updates,
            params.since.unwrap_or(0),
            tx,
        )
        .await;
    });

    let events = ReceiverStream::new(rx).map(|(revision, bytes)| {
        let config = String::from_utf8_lossy(&bytes).into_owned();
        let payload = serde_json::json!({ "revision": revision, "config": config });
        Ok::<_, Infallible>(Event::default().data(payload.to_string()))
    });
    Sse::new(events)
        .keep_alive(KeepAlive::default())
        .into_response()
}

/// Sends the catch-up range for `since`, then tails `updates` for whatever
/// [`submit_config`]/[`promote`] accept or change next, forever (until the
/// receiving end of `tx` drops — the client disconnected). A
/// [`broadcast::error::RecvError::Lagged`] (the worker fell behind a burst
/// of submissions) just re-runs the catch-up query from wherever it last
/// got to — every revision lives in `store` forever, so nothing is lost,
/// only replayed.
///
/// Slice 7: every candidate revision is filtered through
/// [`AppState::is_visible`] for `group` before being sent, and `last_sent`
/// only ever advances *past* an invisible one — a revision this subscriber
/// can't see yet is simply left for the next signal (its own later
/// `promote`, or any subsequent submission) to re-evaluate, rather than
/// being permanently skipped. For `group: None` and every revision that
/// predates this slice (always `Stage::promoted`), every candidate is
/// trivially visible and this is byte-for-byte the pre-slice-7 behavior.
async fn subscribe_worker(
    store: Arc<Store>,
    stage: crate::kv::Tree,
    group: Option<String>,
    max_schema: u32,
    mut updates: broadcast::Receiver<u64>,
    since: u64,
    tx: mpsc::Sender<(u64, RevisionBytes)>,
) {
    let group = group.as_deref();
    let mut last_sent = since;
    let mut scanned = since;

    if !catch_up(
        &store,
        &stage,
        group,
        max_schema,
        &mut last_sent,
        &mut scanned,
        &tx,
    )
    .await
    {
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
            Ok(revision) if revision <= last_sent => {} // already sent by catch-up
            Ok(revision) if !is_visible(&stage, revision, group) => {} // not (yet) ours to see
            // Replay from the cursor rather than fetching just `revision`: a
            // snapshot install wakes once, for its newest revision, and the
            // ones before it must still be sent.
            Ok(_) => {
                if !catch_up(
                    &store,
                    &stage,
                    group,
                    max_schema,
                    &mut last_sent,
                    &mut scanned,
                    &tx,
                )
                .await
                {
                    return;
                }
            }
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                tracing::warn!(skipped, "subscriber lagged; replaying from the store");
                if !catch_up(
                    &store,
                    &stage,
                    group,
                    max_schema,
                    &mut last_sent,
                    &mut scanned,
                    &tx,
                )
                .await
                {
                    return;
                }
            }
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

/// Sends every *visible-to-`group`* revision that needs no more than `max_schema` after `*last_sent`, advancing
/// it only for the ones actually sent — see [`subscribe_worker`]'s doc on
/// why an invisible one doesn't advance the cursor. Returns `false` if the
/// receiver dropped (stop the worker).
async fn catch_up(
    store: &Store,
    stage: &crate::kv::Tree,
    group: Option<&str>,
    max_schema: u32,
    last_sent: &mut u64,
    scanned: &mut u64,
    tx: &mpsc::Sender<(u64, RevisionBytes)>,
) -> bool {
    // `scanned` is the highest revision the subscriber will never be sent (too new a schema)
    // with nothing still-undecided before it, so the next pass starts after it instead of
    // rescanning those revisions.
    let mut from = (*last_sent).max(*scanned);
    let mut settled = true;
    loop {
        let revisions = match store.revisions_page(from, CATCH_UP_PAGE) {
            Ok(r) => r,
            Err(e) => {
                tracing::error!(error = %e, "store error building the catch-up range");
                return false;
            }
        };
        let page_len = revisions.len();
        for (revision, bytes) in revisions {
            from = revision;
            if !is_visible(stage, revision, group) {
                settled = false;
                continue;
            }
            let needed =
                wayhouse_config::version::declared_schema_version(&String::from_utf8_lossy(&bytes));
            if needed > max_schema {
                tracing::debug!(
                    revision,
                    needed,
                    max_schema,
                    "not sending a revision newer than the subscriber's config schema"
                );
                if settled {
                    *scanned = revision;
                }
                continue;
            }
            // A scrubbed revision is history (a newer one replaced it): nothing to apply, and a
            // proxy would only reject it.
            if wayhouse_config::has_redacted_secret(&String::from_utf8_lossy(&bytes)) {
                if settled {
                    *scanned = revision;
                }
                continue;
            }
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

/// Free-function form of [`AppState::is_visible`] — `subscribe_worker`
/// holds a bare `stage` tree (cloned out of `AppState` once, at subscribe
/// time) rather than a whole `AppState`, so its tests don't need to spin up
/// everything else `AppState` carries just to check visibility.
fn is_visible(stage: &crate::kv::Tree, revision: u64, group: Option<&str>) -> bool {
    read_stage(stage, revision).visible_to(group)
}

/// Reads `revision`'s [`Stage`], failing closed ([`Stage::hidden`], logged)
/// when the entry is missing, unreadable or undecodable.
fn read_stage(stage: &crate::kv::Tree, revision: u64) -> Stage {
    match stage.get(encode_rev(revision)) {
        Ok(Some(v)) => serde_json::from_slice(&v).unwrap_or_else(|e| {
            tracing::error!(revision, error = %e, "undecodable stage entry; hiding the revision");
            Stage::hidden()
        }),
        Ok(None) => {
            tracing::warn!(revision, "revision has no stage entry; hiding it");
            Stage::hidden()
        }
        Err(e) => {
            tracing::error!(revision, error = %e, "unreadable stage entry; hiding the revision");
            Stage::hidden()
        }
    }
}

#[allow(clippy::needless_pass_by_value)] // the stage is built inline by every caller
fn store_error_response(e: StoreError) -> Response {
    if let StoreError::StaleBase { current } = e {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"error": e.to_string(), "current": current})),
        )
            .into_response();
    }
    tracing::error!(error = %e, "store error serving the config API");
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
    use axum::http::Request;
    use tower::ServiceExt;

    fn test_state() -> (AppState, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        (
            AppState::new(store, None, RoleHandle::new(Role::Standalone)),
            dir,
        )
    }

    const VALID_CONFIG: &str = r#"
pools:
  - name: mc
    targets: ["127.0.0.1:25566"]
listeners:
  - name: main
    bind: "0.0.0.0:25565"
    protocol: tcp
    pool: mc
"#;

    #[tokio::test]
    async fn get_config_before_any_submission_is_404() {
        let (state, _dir) = test_state();
        let app = router(state);
        let resp = app
            .oneshot(Request::get("/config").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_valid_submission_is_accepted_and_becomes_current() {
        let (state, _dir) = test_state();
        let app = router(state);

        let resp = app
            .clone()
            .oneshot(
                Request::post("/config")
                    .body(Body::from(VALID_CONFIG))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let resp = app
            .oneshot(Request::get("/config").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get("X-Config-Revision").unwrap(), "1");
    }

    #[tokio::test]
    async fn an_invalid_submission_is_rejected_and_leaves_current_untouched() {
        let (state, _dir) = test_state();
        let app = router(state);

        app.clone()
            .oneshot(
                Request::post("/config")
                    .body(Body::from(VALID_CONFIG))
                    .unwrap(),
            )
            .await
            .unwrap();

        let resp = app
            .clone()
            .oneshot(
                Request::post("/config")
                    .body(Body::from("not: [valid, yaml: at all"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);

        let resp = app
            .oneshot(Request::get("/config").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(
            resp.headers().get("X-Config-Revision").unwrap(),
            "1",
            "the rejected submission must not have bumped the current revision"
        );
    }

    /// The `stage` tree in `store`'s own database, as `AppState::new` opens it.
    fn test_stage_tree(store: &Store) -> crate::kv::Tree {
        store.db().open_tree("stage").unwrap()
    }

    /// Puts `bytes` as a promoted revision — a revision with no stage entry
    /// is hidden (fail closed), so bare-`Store` tests must stage explicitly.
    fn put_promoted(store: &Store, bytes: &[u8]) -> u64 {
        let tree = test_stage_tree(store);
        store
            .put_with(bytes.to_vec(), &|revision| {
                vec![SiblingWrite {
                    tree: &tree,
                    key: encode_rev(revision).to_vec(),
                    value: Some(stage_bytes(&Stage::promoted())),
                }]
            })
            .unwrap()
    }

    #[tokio::test]
    async fn subscribe_worker_sends_the_catch_up_range_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let rev1 = put_promoted(&store, b"one");
        let rev2 = put_promoted(&store, b"two");

        let (_updates_tx, updates_rx) = broadcast::channel(8);
        let (tx, mut rx) = mpsc::channel(8);
        tokio::spawn(subscribe_worker(
            store.clone(),
            test_stage_tree(&store),
            None,
            1,
            updates_rx,
            0,
            tx,
        ));

        assert_eq!(rx.recv().await.unwrap(), (rev1, b"one".to_vec()));
        assert_eq!(rx.recv().await.unwrap(), (rev2, b"two".to_vec()));
    }

    /// E4-controller-api-4: a catch-up longer than one page arrives complete and in order.
    #[tokio::test]
    async fn catch_up_pages_through_a_long_log_without_losing_or_reordering_revisions() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let total = CATCH_UP_PAGE * 2 + 5;
        let revs: Vec<u64> = (0..total)
            .map(|i| put_promoted(&store, format!("rev {i}").as_bytes()))
            .collect();
        let (_updates_tx, updates_rx) = broadcast::channel(8);
        let (tx, mut rx) = mpsc::channel(8);
        tokio::spawn(subscribe_worker(
            store.clone(),
            test_stage_tree(&store),
            None,
            1,
            updates_rx,
            0,
            tx,
        ));
        for (i, rev) in revs.iter().enumerate() {
            assert_eq!(
                rx.recv().await.unwrap(),
                (*rev, format!("rev {i}").into_bytes())
            );
        }
    }

    /// E4-controller-api-4: streams past the cap are refused with 503 and a retry hint, and a
    /// stream that ends gives its slot back.
    #[tokio::test]
    async fn subscribers_past_the_cap_are_refused_and_a_closed_stream_frees_its_slot() {
        let (state, _dir) = test_state();
        let held: Vec<_> = (0..MAX_SUBSCRIBERS)
            .map(|_| state.subscribers.clone().try_acquire_owned().unwrap())
            .collect();
        let app = router(state.clone());
        let resp = app
            .clone()
            .oneshot(
                Request::get("/config/subscribe")
                    .header(
                        wayhouse_http::protocol::HEADER,
                        wayhouse_http::protocol::ProtocolVersion::CURRENT.to_string(),
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(resp.headers()[axum::http::header::RETRY_AFTER], "5");
        drop(held);
        let resp = app
            .oneshot(
                Request::get("/config/subscribe")
                    .header(
                        wayhouse_http::protocol::HEADER,
                        wayhouse_http::protocol::ProtocolVersion::CURRENT.to_string(),
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    /// An idle subscriber that disconnects gives its slot back at once, not at the next
    /// revision: 1024 dead connections must not lock real proxies out.
    #[tokio::test]
    async fn an_idle_subscriber_that_disconnects_releases_its_slot() {
        let (state, _dir) = test_state();
        let app = router(state.clone());
        let resp = app
            .oneshot(
                Request::get("/config/subscribe")
                    .header(
                        wayhouse_http::protocol::HEADER,
                        wayhouse_http::protocol::ProtocolVersion::CURRENT.to_string(),
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(state.subscribers.available_permits(), MAX_SUBSCRIBERS - 1);
        // The client goes away without a single revision having been written.
        drop(resp);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while state.subscribers.available_permits() != MAX_SUBSCRIBERS {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the permit came back");
    }

    #[tokio::test]
    async fn subscribe_worker_tails_a_revision_accepted_after_it_started() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let rev1 = put_promoted(&store, b"one");

        let (updates_tx, updates_rx) = broadcast::channel(8);
        let (tx, mut rx) = mpsc::channel(8);
        tokio::spawn(subscribe_worker(
            store.clone(),
            test_stage_tree(&store),
            None,
            1,
            updates_rx,
            0,
            tx,
        ));

        assert_eq!(rx.recv().await.unwrap(), (rev1, b"one".to_vec()));

        let rev2 = put_promoted(&store, b"two");
        updates_tx.send(rev2).unwrap();
        assert_eq!(rx.recv().await.unwrap(), (rev2, b"two".to_vec()));
    }

    #[tokio::test]
    async fn subscribe_worker_since_a_revision_skips_everything_up_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let rev1 = put_promoted(&store, b"one");
        let rev2 = put_promoted(&store, b"two");

        let (_updates_tx, updates_rx) = broadcast::channel(8);
        let (tx, mut rx) = mpsc::channel(8);
        tokio::spawn(subscribe_worker(
            store.clone(),
            test_stage_tree(&store),
            None,
            1,
            updates_rx,
            rev1,
            tx,
        ));

        assert_eq!(rx.recv().await.unwrap(), (rev2, b"two".to_vec()));
    }

    #[tokio::test]
    async fn subscribe_worker_skips_revisions_newer_than_the_subscribers_schema() {
        // A 0.1.0 proxy (schema 1) must never be sent a document it cannot parse (#202).
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let rev1 = put_promoted(&store, b"schema_version: 1\n");
        let _rev2 = put_promoted(&store, b"schema_version: 2\n");

        let (updates_tx, updates_rx) = broadcast::channel(8);
        let (tx, mut rx) = mpsc::channel(8);
        tokio::spawn(subscribe_worker(
            store.clone(),
            test_stage_tree(&store),
            None,
            1,
            updates_rx,
            0,
            tx,
        ));
        assert_eq!(rx.recv().await.unwrap().0, rev1);

        // Tailing: a new schema-2 revision is skipped, a later schema-1 one is sent.
        let rev3 = put_promoted(&store, b"schema_version: 2\n");
        updates_tx.send(rev3).unwrap();
        let rev4 = put_promoted(&store, b"pools: []\n");
        updates_tx.send(rev4).unwrap();
        assert_eq!(rx.recv().await.unwrap().0, rev4);
    }

    #[tokio::test]
    async fn the_initial_fetch_returns_the_newest_revision_the_caller_can_parse() {
        let (state, _dir) = test_state();
        let old = put_promoted(&state.store, b"schema_version: 1\n");
        let _new = put_promoted(&state.store, b"schema_version: 2\n");
        assert_eq!(
            state.current_for_group(None, Some(1)).unwrap().unwrap().0,
            old
        );
        assert_eq!(
            state.current_for_group(None, Some(2)).unwrap().unwrap().0,
            old + 1
        );
        assert_eq!(
            state.current_for_group(None, None).unwrap().unwrap().0,
            old + 1
        );
    }

    #[tokio::test]
    async fn a_scrubbed_revision_is_never_served_as_the_current_one() {
        let (state, _dir) = test_state();
        let scrubbed = b"schema_version: 1\nsettings:\n  admin:\n    auth_token: '[redacted]'\n";
        let old = put_promoted(&state.store, scrubbed);
        let _new = put_promoted(&state.store, b"schema_version: 2\n");
        // A proxy that only parses schema 1 gets nothing rather than a config without its token.
        assert!(state.current_for_group(None, Some(1)).unwrap().is_none());
        assert_eq!(
            state.current_for_group(None, None).unwrap().unwrap().0,
            old + 1
        );
    }

    #[tokio::test]
    async fn subscribe_worker_sends_everything_to_a_current_subscriber() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let rev1 = put_promoted(&store, b"schema_version: 1\n");
        let rev2 = put_promoted(&store, b"schema_version: 2\n");
        let (_updates_tx, updates_rx) = broadcast::channel(8);
        let (tx, mut rx) = mpsc::channel(8);
        tokio::spawn(subscribe_worker(
            store.clone(),
            test_stage_tree(&store),
            None,
            2,
            updates_rx,
            0,
            tx,
        ));
        assert_eq!(rx.recv().await.unwrap().0, rev1);
        assert_eq!(rx.recv().await.unwrap().0, rev2);
    }

    #[tokio::test]
    async fn a_lagged_subscriber_replays_from_the_store_instead_of_losing_revisions() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let rev1 = put_promoted(&store, b"one");

        let (updates_tx, updates_rx) = broadcast::channel(1);
        let (tx, mut rx) = mpsc::channel(8);
        tokio::spawn(subscribe_worker(
            store.clone(),
            test_stage_tree(&store),
            None,
            1,
            updates_rx,
            0,
            tx,
        ));

        // Initial catch-up delivers rev1.
        assert_eq!(rx.recv().await.unwrap(), (rev1, b"one".to_vec()));

        // Two more revisions land back-to-back; a capacity-1 broadcast
        // channel can only hold the last notification, so whether or not
        // the worker's next `recv()` actually observes `Lagged` (it may win
        // the race and see `rev2` directly) is a scheduling detail — either
        // way it must end up delivering *both* rev2 and rev3, never skip
        // straight to rev3.
        let rev2 = put_promoted(&store, b"two");
        let rev3 = put_promoted(&store, b"three");
        updates_tx.send(rev2).unwrap();
        updates_tx.send(rev3).unwrap();

        assert_eq!(rx.recv().await.unwrap(), (rev2, b"two".to_vec()));
        assert_eq!(rx.recv().await.unwrap(), (rev3, b"three".to_vec()));
    }

    const OTHER_VALID_CONFIG: &str = r#"
pools:
  - name: mc
    targets: ["127.0.0.1:9999"]
listeners:
  - name: main
    bind: "0.0.0.0:25565"
    protocol: tcp
    pool: mc
"#;

    async fn submit(app: &Router, body: &'static str) -> u64 {
        let resp = app
            .clone()
            .oneshot(Request::post("/config").body(Body::from(body)).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        json["revision"].as_u64().unwrap()
    }

    #[tokio::test]
    async fn list_revisions_reports_size_and_marks_current() {
        let (state, _dir) = test_state();
        let app = router(state);
        let rev1 = submit(&app, VALID_CONFIG).await;
        let rev2 = submit(&app, OTHER_VALID_CONFIG).await;

        let resp = app
            .oneshot(
                Request::get("/config/revisions")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let list: Vec<serde_json::Value> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0]["revision"], rev1);
        assert_eq!(list[0]["current"], false);
        assert_eq!(list[1]["revision"], rev2);
        assert_eq!(list[1]["current"], true);
        assert_eq!(list[0]["size_bytes"], VALID_CONFIG.len());
    }

    #[tokio::test]
    async fn get_revision_returns_a_past_revisions_text_and_404s_a_missing_one() {
        let (state, _dir) = test_state();
        let app = router(state);
        let rev1 = submit(&app, VALID_CONFIG).await;

        let resp = app
            .clone()
            .oneshot(
                Request::get(format!("/config/revisions/{rev1}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(bytes, VALID_CONFIG.as_bytes());

        let resp = app
            .oneshot(
                Request::get("/config/revisions/9999")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn a_redacted_read_never_hands_out_text_it_cannot_parse() {
        // Not a document, so the redactor finds nothing; the text must still not go out as is.
        let broken = b"settings: [admin: {auth_token: \"leaky-admin-token-0123456789\"";
        assert!(!scrubbed(broken, true).contains("leaky-admin-token"));
        assert!(scrubbed(broken, false).contains("leaky-admin-token"));
        // A document with nothing to hide is returned as it is.
        assert_eq!(scrubbed(b"pools: {}\n", true), "pools: {}\n");
    }

    #[tokio::test]
    async fn a_redacted_read_hides_inline_secrets_in_the_config_a_revision_and_a_diff() {
        let (state, _dir) = test_state();
        let app = router(state);
        // `submit` wants 'static text.
        let with = |token: &str| -> &'static str {
            Box::leak(
                format!("{VALID_CONFIG}settings:\n  admin:\n    auth_token: \"{token}\"\n")
                    .into_boxed_str(),
            )
        };
        let rev1 = submit(&app, with("first-admin-token-0123456789")).await;
        submit(&app, with("second-admin-token-0123456789")).await;
        let read = |uri: String| {
            let app = app.clone();
            async move {
                let resp = app
                    .oneshot(Request::get(uri).body(Body::empty()).unwrap())
                    .await
                    .unwrap();
                assert_eq!(resp.status(), StatusCode::OK);
                let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                    .await
                    .unwrap();
                String::from_utf8(bytes.to_vec()).unwrap()
            }
        };
        for path in [
            "/config".to_string(),
            format!("/config/revisions/{rev1}"),
            format!("/config/revisions/{rev1}/diff"),
        ] {
            let plain = read(path.clone()).await;
            assert!(plain.contains("admin-token-0123"), "{path}: {plain}");
            let sep = if path.contains('?') { '&' } else { '?' };
            let redacted = read(format!("{path}{sep}redact=true")).await;
            assert!(!redacted.contains("admin-token-0123"), "{path}: {redacted}");
        }
    }

    #[tokio::test]
    async fn diff_against_current_shows_the_changed_line() {
        let (state, _dir) = test_state();
        let app = router(state);
        let rev1 = submit(&app, VALID_CONFIG).await;
        submit(&app, OTHER_VALID_CONFIG).await;

        let resp = app
            .oneshot(
                Request::get(format!("/config/revisions/{rev1}/diff"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(text.contains("-    targets: [\"127.0.0.1:25566\"]"));
        assert!(text.contains("+    targets: [\"127.0.0.1:9999\"]"));
    }

    #[tokio::test]
    async fn rollback_resubmits_the_old_bytes_as_a_new_revision() {
        let (state, _dir) = test_state();
        let app = router(state);
        let rev1 = submit(&app, VALID_CONFIG).await;
        submit(&app, OTHER_VALID_CONFIG).await;

        let resp = app
            .clone()
            .oneshot(
                Request::post(format!("/config/rollback/{rev1}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let rollback_rev = json["revision"].as_u64().unwrap();
        assert_eq!(
            rollback_rev, 3,
            "a rollback is a new revision, never a rewrite of history"
        );

        let resp = app
            .oneshot(Request::get("/config").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(bytes, VALID_CONFIG.as_bytes());
    }

    #[tokio::test]
    async fn rollback_to_a_missing_revision_is_404() {
        let (state, _dir) = test_state();
        let app = router(state);
        let resp = app
            .oneshot(
                Request::post("/config/rollback/9999")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_missing_token_is_unauthorized_when_one_is_configured() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let state = AppState::new(
            store,
            crate::fixed_token("secret"),
            RoleHandle::new(Role::Standalone),
        );
        let app = router(state);

        let resp = app
            .clone()
            .oneshot(Request::get("/config").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        let resp = app
            .oneshot(
                Request::get("/config")
                    .header("Authorization", "Bearer wrong")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_slave_tier_rejects_direct_writes() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        // Seed a revision the way a real slave would (via `apply_revision`,
        // never `submit()`) so the rollback path below has something to
        // find before it hits the role gate.
        store.put(VALID_CONFIG.as_bytes().to_vec()).unwrap();
        let state = AppState::new(store, None, RoleHandle::new(Role::Slave));
        let app = router(state);

        let resp = app
            .clone()
            .oneshot(
                Request::post("/config")
                    .body(Body::from(VALID_CONFIG))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Rollback is a re-submission under the hood — must be rejected too.
        let resp = app
            .oneshot(
                Request::post("/config/rollback/1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn a_config_write_waits_out_an_adoption_and_is_then_refused() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let role = RoleHandle::new(Role::Standalone);
        let app = router(AppState::new(store.clone(), None, role.clone()));

        let adoption = role.adoption_gate().await;
        let write = tokio::spawn(async move {
            app.oneshot(
                Request::post("/config")
                    .body(Body::from(VALID_CONFIG))
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(
            !write.is_finished(),
            "a write must not run while an adoption holds the gate"
        );

        role.set(Role::Slave);
        drop(adoption);
        assert_eq!(write.await.unwrap(), StatusCode::FORBIDDEN);
        assert_eq!(store.current_revision().unwrap(), None);
    }

    #[tokio::test]
    async fn apply_revision_bypasses_the_slave_write_gate() {
        // `crate::parent_client` calls `apply_revision` directly, never
        // `submit()` — this is what lets a slave *hold* revisions while
        // still rejecting direct writes through the HTTP API.
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let state = AppState::new(store, None, RoleHandle::new(Role::Slave));
        let revision = state.apply_revision(b"pools: []".to_vec()).unwrap();
        assert_eq!(revision, 1);
        assert_eq!(state.store.current_revision().unwrap(), Some(1));
    }

    #[tokio::test]
    async fn the_right_token_is_admitted() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let state = AppState::new(
            store,
            crate::fixed_token("secret"),
            RoleHandle::new(Role::Standalone),
        );
        let app = router(state);

        let resp = app
            .oneshot(
                Request::get("/config")
                    .header("Authorization", "Bearer secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        // No config submitted yet in this fresh store — 404, not 401, proves
        // the request got *past* the auth layer.
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    // --- Slice 7: staged / canary rollout ---

    #[tokio::test]
    async fn a_plain_submission_is_immediately_promoted_and_visible_to_everyone() {
        let (state, _dir) = test_state();
        let app = router(state);
        submit(&app, VALID_CONFIG).await;

        let resp = app
            .oneshot(Request::get("/config").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get("X-Config-Revision").unwrap(), "1");
    }

    #[tokio::test]
    async fn a_canary_submission_is_hidden_from_a_plain_get_and_from_other_groups() {
        let (state, _dir) = test_state();
        let app = router(state);
        submit(&app, VALID_CONFIG).await;

        let resp = app
            .clone()
            .oneshot(
                Request::post("/config?stage=canary&group=region-a")
                    .body(Body::from(OTHER_VALID_CONFIG))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // No group: still sees the last promoted revision (1), not the canary.
        let resp = app
            .clone()
            .oneshot(Request::get("/config").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.headers().get("X-Config-Revision").unwrap(), "1");

        // A different group: same — not enrolled in region-a.
        let resp = app
            .clone()
            .oneshot(
                Request::get("/config?group=region-b")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.headers().get("X-Config-Revision").unwrap(), "1");

        // region-a: sees the canary revision (2).
        let resp = app
            .oneshot(
                Request::get("/config?group=region-a")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.headers().get("X-Config-Revision").unwrap(), "2");
    }

    #[tokio::test]
    async fn a_canary_group_is_stored_trimmed_and_length_capped() {
        let (state, _dir) = test_state();
        let app = router(state);
        submit(&app, VALID_CONFIG).await;
        let post = |group: String| {
            let app = app.clone();
            async move {
                app.oneshot(
                    Request::post(format!("/config?stage=canary&group={group}"))
                        .body(Body::from(OTHER_VALID_CONFIG))
                        .unwrap(),
                )
                .await
                .unwrap()
                .status()
            }
        };
        assert_eq!(post("%20region-a%20".into()).await, StatusCode::OK);
        let resp = app
            .clone()
            .oneshot(
                Request::get("/config?group=region-a")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.headers().get("X-Config-Revision").unwrap(), "2");
        assert_eq!(post("g".repeat(129)).await, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn promoting_a_canary_revision_makes_it_visible_to_everyone() {
        let (state, _dir) = test_state();
        let app = router(state);
        submit(&app, VALID_CONFIG).await;
        app.clone()
            .oneshot(
                Request::post("/config?stage=canary&group=region-a")
                    .body(Body::from(OTHER_VALID_CONFIG))
                    .unwrap(),
            )
            .await
            .unwrap();

        let resp = app
            .clone()
            .oneshot(
                Request::post("/config/promote/2")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let resp = app
            .oneshot(Request::get("/config").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.headers().get("X-Config-Revision").unwrap(), "2");
    }

    #[tokio::test]
    async fn promoting_a_missing_revision_is_404() {
        let (state, _dir) = test_state();
        let app = router(state);
        let resp = app
            .oneshot(
                Request::post("/config/promote/9999")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn canary_without_a_group_is_a_bad_request() {
        let (state, _dir) = test_state();
        let app = router(state);
        let resp = app
            .oneshot(
                Request::post("/config?stage=canary")
                    .body(Body::from(VALID_CONFIG))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn list_revisions_reports_stage() {
        let (state, _dir) = test_state();
        let app = router(state);
        submit(&app, VALID_CONFIG).await;
        app.clone()
            .oneshot(
                Request::post("/config?stage=canary&group=region-a")
                    .body(Body::from(OTHER_VALID_CONFIG))
                    .unwrap(),
            )
            .await
            .unwrap();

        let resp = app
            .oneshot(
                Request::get("/config/revisions")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let list: Vec<serde_json::Value> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(list[0]["promoted"], true);
        assert_eq!(list[1]["promoted"], false);
        assert_eq!(list[1]["canary_groups"], serde_json::json!(["region-a"]));
    }

    #[tokio::test]
    async fn an_x_actor_header_is_recorded_and_surfaced() {
        let (state, _dir) = test_state();
        let app = router(state);
        app.clone()
            .oneshot(
                Request::post("/config")
                    .header("X-Actor", "alice")
                    .body(Body::from(VALID_CONFIG))
                    .unwrap(),
            )
            .await
            .unwrap();

        let resp = app
            .oneshot(
                Request::get("/config/revisions")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let list: Vec<serde_json::Value> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(list[0]["actor"], "alice");
    }

    #[tokio::test]
    async fn no_x_actor_header_leaves_actor_null() {
        let (state, _dir) = test_state();
        let app = router(state);
        submit(&app, VALID_CONFIG).await;

        let resp = app
            .oneshot(
                Request::get("/config/revisions")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let list: Vec<serde_json::Value> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(list[0]["actor"], serde_json::Value::Null);
    }

    #[tokio::test]
    async fn subscribe_worker_holds_back_an_unpromoted_canary_revision_until_promoted() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let rev1 = put_promoted(&store, b"one");
        let stage_tree = test_stage_tree(&store);
        // rev2 is canary-only, not visible to a group-less subscriber.
        let rev2 = store
            .put_with(b"two".to_vec(), &|revision| {
                vec![SiblingWrite {
                    tree: &stage_tree,
                    key: encode_rev(revision).to_vec(),
                    value: Some(stage_bytes(&Stage::canary("region-a".into()))),
                }]
            })
            .unwrap();

        let (updates_tx, updates_rx) = broadcast::channel(8);
        let (tx, mut rx) = mpsc::channel(8);
        tokio::spawn(subscribe_worker(
            store,
            stage_tree.clone(),
            None,
            1,
            updates_rx,
            0,
            tx,
        ));

        // Only rev1 shows up in the catch-up range; rev2 stays held back.
        assert_eq!(rx.recv().await.unwrap(), (rev1, b"one".to_vec()));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), rx.recv())
                .await
                .is_err(),
            "an un-promoted canary revision must not reach a group-less subscriber"
        );

        // Promoting rev2 and re-signaling makes it visible on the next tick.
        stage_tree
            .insert(
                encode_rev(rev2),
                serde_json::to_vec(&Stage::promoted()).unwrap(),
            )
            .unwrap();
        updates_tx.send(rev2).unwrap();
        assert_eq!(rx.recv().await.unwrap(), (rev2, b"two".to_vec()));
    }

    #[test]
    fn a_revision_with_no_stage_entry_is_hidden_from_everyone() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let stage_tree = store.db().open_tree("stage").unwrap();
        let rev = store.put(b"one".to_vec()).unwrap();
        assert!(!is_visible(&stage_tree, rev, None));
        assert!(!is_visible(&stage_tree, rev, Some("canary")));
    }

    #[test]
    fn an_undecodable_stage_entry_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let stage_tree = store.db().open_tree("stage").unwrap();
        let rev = store.put(b"one".to_vec()).unwrap();
        stage_tree.insert(encode_rev(rev), b"not json").unwrap();
        assert!(!is_visible(&stage_tree, rev, None));
    }

    #[tokio::test]
    async fn config_subscribe_rejects_other_major() {
        let (state, _dir) = test_state();
        let resp = router(state)
            .oneshot(
                Request::get("/config/subscribe")
                    .header(wayhouse_http::protocol::HEADER, "2.0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        // Refused before the SSE stream starts, not mid-stream.
        assert_eq!(resp.status(), StatusCode::UPGRADE_REQUIRED);
        assert_ne!(
            resp.headers()
                .get("content-type")
                .map(axum::http::HeaderValue::as_bytes),
            Some(&b"text/event-stream"[..])
        );
    }

    #[tokio::test]
    async fn admin_routes_ignore_the_header() {
        let (state, _dir) = test_state();
        let resp = router(state)
            .oneshot(
                Request::get("/config/revisions")
                    .header(wayhouse_http::protocol::HEADER, "banana")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    async fn status_and_error(resp: Response) -> (StatusCode, String) {
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    async fn submit_text(app: &Router, body: String) -> Response {
        app.clone()
            .oneshot(Request::post("/config").body(Body::from(body)).unwrap())
            .await
            .unwrap()
    }

    async fn validate_text(app: &Router, body: String) -> Response {
        app.clone()
            .oneshot(
                Request::post("/config/validate")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn validate_accepts_a_good_document_without_a_revision() {
        let (state, _dir) = test_state();
        let store = state.store.clone();
        let app = router(state);
        let resp = validate_text(&app, format!("schema_version: 2\n{VALID_CONFIG}")).await;
        let (status, body) = status_and_error(resp).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v, serde_json::json!({"ok": true, "schema_version": 2}));
        assert_eq!(store.current_revision().unwrap(), None);
    }

    #[tokio::test]
    async fn validate_and_submit_refuse_a_secret_every_proxy_would_refuse_at_start() {
        let (state, _dir) = test_state();
        let store = state.store.clone();
        let app = router(state);
        let weak = format!(
            "schema_version: 2\nsettings:\n  failure_domain: r1\n  gossip:\n    bind: \"10.0.0.9:7946\"\n    psk: a\n{}",
            VALID_CONFIG.replace("settings:\n", "")
        );
        for resp in [
            validate_text(&app, weak.clone()).await,
            submit_text(&app, weak).await,
        ] {
            let (status, body) = status_and_error(resp).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
            assert!(body.contains("settings.gossip.psk"), "{body}");
        }
        assert_eq!(store.current_revision().unwrap(), None);
    }

    #[tokio::test]
    async fn validate_reports_schema_version_1_when_none_is_declared() {
        let (state, _dir) = test_state();
        let app = router(state);
        let (_, body) = status_and_error(validate_text(&app, VALID_CONFIG.into()).await).await;
        assert!(body.contains(r#""schema_version":1"#), "{body}");
    }

    #[tokio::test]
    async fn validate_rejects_a_bad_document_with_422() {
        let (state, _dir) = test_state();
        let app = router(state);
        let (status, body) =
            status_and_error(validate_text(&app, "not: [valid, yaml: at all".into()).await).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(body.contains("error"), "{body}");
    }

    #[tokio::test]
    async fn validate_applies_the_schema_floor_like_submit() {
        let (state, _dir) = test_state();
        let app = router(state.with_schema_floor(Arc::new(|| Ok(Some(1)))));
        let doc = format!("schema_version: 2\n{VALID_CONFIG}");
        let validated = status_and_error(validate_text(&app, doc.clone()).await).await;
        let submitted = status_and_error(submit_text(&app, doc).await).await;
        assert_eq!(validated.0, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(validated, submitted, "validate must say what submit says");
    }

    #[tokio::test]
    async fn validate_works_on_a_slave() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let app = router(AppState::new(store, None, RoleHandle::new(Role::Slave)));
        let resp = validate_text(&app, VALID_CONFIG.into()).await;
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn validate_is_bearer_protected() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let state = AppState::new(
            store,
            crate::fixed_token("secret"),
            RoleHandle::new(Role::Standalone),
        );
        let app = router(state);
        let resp = validate_text(&app, VALID_CONFIG.into()).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    async fn submit_with_base(app: &Router, base: u64, body: &str) -> Response {
        app.clone()
            .oneshot(
                Request::post(format!("/config?base={base}"))
                    .body(Body::from(body.to_owned()))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    async fn current_text(app: &Router) -> String {
        let resp = app
            .clone()
            .oneshot(Request::get("/config").body(Body::empty()).unwrap())
            .await
            .unwrap();
        status_and_error(resp).await.1
    }

    #[tokio::test]
    async fn submit_with_a_stale_base_is_409_and_keeps_the_other_edit() {
        let (state, _dir) = test_state();
        let app = router(state);
        assert_eq!(
            submit_text(&app, VALID_CONFIG.into()).await.status(),
            StatusCode::OK
        );
        // Someone else (a file edit, curl, another tab) lands revision 2.
        let other = format!("{VALID_CONFIG}\n# edited elsewhere\n");
        assert_eq!(
            submit_text(&app, other.clone()).await.status(),
            StatusCode::OK
        );

        let (status, body) = status_and_error(submit_with_base(&app, 1, VALID_CONFIG).await).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["current"], 2);
        assert!(v["error"].as_str().is_some_and(|e| !e.is_empty()), "{body}");
        assert_eq!(
            current_text(&app).await,
            other,
            "the other edit must survive"
        );
    }

    #[tokio::test]
    async fn submit_with_the_current_base_succeeds() {
        let (state, _dir) = test_state();
        let app = router(state);
        submit_text(&app, VALID_CONFIG.into()).await;
        let (status, body) = status_and_error(submit_with_base(&app, 1, VALID_CONFIG).await).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.contains(r#""revision":2"#), "{body}");
    }

    #[tokio::test]
    async fn base_zero_means_no_revision_yet() {
        let (state, _dir) = test_state();
        let app = router(state);
        assert_eq!(
            submit_with_base(&app, 0, VALID_CONFIG).await.status(),
            StatusCode::OK
        );
        let (status, body) = status_and_error(submit_with_base(&app, 0, VALID_CONFIG).await).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
    }

    /// A client reads the revision everyone gets, not the canary staged above it, so that is the
    /// base it can name.
    #[tokio::test]
    async fn a_staged_canary_does_not_make_the_live_revision_a_stale_base() {
        let (state, _dir) = test_state();
        let app = router(state);
        let canary = |base: u64| {
            Request::post(format!("/config?stage=canary&group=eu&base={base}"))
                .body(Body::from(VALID_CONFIG))
                .unwrap()
        };
        // Also before anything is live: base 0 is what a client that reads a 404 sends.
        for (base, status) in [(0, StatusCode::OK), (0, StatusCode::OK)] {
            assert_eq!(
                app.clone().oneshot(canary(base)).await.unwrap().status(),
                status
            );
        }
        let submit = |base| submit_with_base(&app, base, VALID_CONFIG);
        assert_eq!(submit(0).await.status(), StatusCode::OK); // revision 3, live
        let staged = app.clone().oneshot(canary(3)).await.unwrap();
        assert_eq!(staged.status(), StatusCode::OK); // revision 4
        assert_eq!(submit(3).await.status(), StatusCode::OK); // revision 5, live
        assert_eq!(submit(3).await.status(), StatusCode::CONFLICT);
        assert_eq!(submit(4).await.status(), StatusCode::CONFLICT);
        assert_eq!(submit(9).await.status(), StatusCode::CONFLICT);
        assert_eq!(submit(5).await.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn submit_without_base_is_unchanged() {
        let (state, _dir) = test_state();
        let app = router(state);
        for _ in 0..2 {
            assert_eq!(
                submit_text(&app, VALID_CONFIG.into()).await.status(),
                StatusCode::OK
            );
        }
    }

    #[tokio::test]
    async fn two_concurrent_submits_with_one_base_make_exactly_one_revision() {
        let (state, _dir) = test_state();
        let store = state.store.clone();
        let app = router(state);
        submit_text(&app, VALID_CONFIG.into()).await;
        let (a, b) = tokio::join!(
            tokio::spawn({
                let app = app.clone();
                async move { submit_with_base(&app, 1, VALID_CONFIG).await.status() }
            }),
            tokio::spawn({
                let app = app.clone();
                async move { submit_with_base(&app, 1, VALID_CONFIG).await.status() }
            }),
        );
        let mut statuses = [a.unwrap(), b.unwrap()];
        statuses.sort();
        assert_eq!(statuses, [StatusCode::OK, StatusCode::CONFLICT]);
        assert_eq!(store.current_revision().unwrap(), Some(2));
    }

    #[tokio::test]
    async fn schema_endpoint_returns_the_checked_in_schema() {
        let (state, _dir) = test_state();
        let resp = router(state)
            .oneshot(Request::get("/config/schema").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get("X-Config-Schema-Version").unwrap(),
            &wayhouse_config::version::CONFIG_SCHEMA_VERSION.to_string()
        );
        assert_eq!(
            resp.headers().get("Content-Type").unwrap(),
            "application/json"
        );
        let (_, body) = status_and_error(resp).await;
        assert_eq!(body, wayhouse_config::CONFIG_JSON_SCHEMA);
    }

    #[tokio::test]
    async fn schema_endpoint_is_bearer_protected() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let state = AppState::new(
            store,
            crate::fixed_token("secret"),
            RoleHandle::new(Role::Standalone),
        );
        let resp = router(state)
            .oneshot(Request::get("/config/schema").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn submit_config_with_newer_schema_is_422_and_keeps_current_revision() {
        let (state, _dir) = test_state();
        let app = router(state);
        assert_eq!(
            submit_text(&app, VALID_CONFIG.into()).await.status(),
            StatusCode::OK
        );
        let (status, body) =
            status_and_error(submit_text(&app, format!("schema_version: 5\n{VALID_CONFIG}")).await)
                .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            body.contains("config schema_version 5 is newer than this build supports (max 4)"),
            "{body}"
        );
        let resp = app
            .oneshot(Request::get("/config").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.headers().get("X-Config-Revision").unwrap(), "1");
    }

    #[tokio::test]
    async fn controller_rejects_schema_above_lowest_registered_proxy_max() {
        let (state, _dir) = test_state();
        // A live proxy that understands no schema at all (older than any this
        // build can write): everything above it is refused.
        let app = router(state.with_schema_floor(Arc::new(|| Ok(Some(0)))));
        let (status, body) =
            status_and_error(submit_text(&app, format!("schema_version: 1\n{VALID_CONFIG}")).await)
                .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            body.contains("oldest live proxy supports (max 0)"),
            "{body}"
        );
        let resp = app
            .oneshot(Request::get("/config").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "nothing was stored");
    }

    #[tokio::test]
    async fn an_unreadable_proxy_registry_fails_the_schema_gate_closed() {
        let (state, _dir) = test_state();
        let app =
            router(state.with_schema_floor(Arc::new(|| Err("registry unreadable".to_string()))));
        let (status, body) = status_and_error(submit_text(&app, VALID_CONFIG.into()).await).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert!(body.contains("registry is unreadable"), "{body}");
        let resp = app
            .oneshot(Request::get("/config").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "nothing was stored");
    }

    #[tokio::test]
    async fn schema_at_or_below_the_floor_is_accepted() {
        let (state, _dir) = test_state();
        let app = router(state.with_schema_floor(Arc::new(|| Ok(Some(1)))));
        assert_eq!(
            submit_text(&app, VALID_CONFIG.into()).await.status(),
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn a_document_that_declares_no_schema_still_reaches_pre_versioning_proxies() {
        let (state, _dir) = test_state();
        // Floor 0: a live proxy that predates `schema_version`. It parses a document
        // without the key, and rejects one with it.
        let app = router(state.with_schema_floor(Arc::new(|| Ok(Some(0)))));
        assert_eq!(
            submit_text(&app, VALID_CONFIG.into()).await.status(),
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn promote_checks_the_floor_a_late_registering_proxy_may_have_lowered() {
        let (state, _dir) = test_state();
        let floor = Arc::new(std::sync::atomic::AtomicU32::new(1));
        let f = floor.clone();
        let app = router(state.with_schema_floor(Arc::new(move || {
            Ok(Some(f.load(std::sync::atomic::Ordering::SeqCst)))
        })));
        let staged = app
            .clone()
            .oneshot(
                Request::post("/config?stage=canary&group=eu")
                    .body(Body::from(format!("schema_version: 1\n{VALID_CONFIG}")))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(staged.status(), StatusCode::OK);
        // A proxy that predates the field registers after the staging.
        floor.store(0, std::sync::atomic::Ordering::SeqCst);
        let promote = app
            .clone()
            .oneshot(
                Request::post("/config/promote/1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let (status, body) = status_and_error(promote).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(
            body.contains("oldest live proxy supports (max 0)"),
            "{body}"
        );
        // Back at the document's own level it promotes.
        floor.store(1, std::sync::atomic::Ordering::SeqCst);
        let promote = app
            .oneshot(
                Request::post("/config/promote/1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(promote.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn promote_fails_closed_when_the_stored_revision_cannot_be_parsed() {
        let (state, _dir) = test_state();
        state
            .apply_revision_with_stage_and_actor(
                b"pools: [this is not a config".to_vec(),
                Stage {
                    promoted: false,
                    canary_groups: vec!["eu".into()],
                },
                None,
            )
            .unwrap();
        let app = router(state.with_schema_floor(Arc::new(|| Ok(Some(0)))));
        let promote = app
            .oneshot(
                Request::post("/config/promote/1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let (status, body) = status_and_error(promote).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(body.contains("revision 1"), "{body}");
    }

    #[tokio::test]
    async fn promote_without_a_schema_gate_does_not_parse_the_revision() {
        let (state, _dir) = test_state();
        state
            .apply_revision_with_stage_and_actor(
                b"pools: [this is not a config".to_vec(),
                Stage {
                    promoted: false,
                    canary_groups: vec!["eu".into()],
                },
                None,
            )
            .unwrap();
        let promote = router(state)
            .oneshot(
                Request::post("/config/promote/1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(promote.status(), StatusCode::OK);
    }

    const TOKEN_ONE: &str = "first-admin-token-0123456789";
    const TOKEN_TWO: &str = "second-admin-token-0123456789";

    fn with_token(token: &str, extra_pool: bool) -> String {
        let extra = if extra_pool {
            "  - name: extra\n    targets: [\"127.0.0.1:25567\"]\n"
        } else {
            ""
        };
        format!(
            "settings:\n  admin:\n    auth_token: \"{token}\"\npools:\n  - name: mc\n    targets: [\"127.0.0.1:25566\"]\n{extra}listeners:\n  - name: main\n    bind: \"0.0.0.0:25565\"\n    protocol: tcp\n    pool: mc\n"
        )
    }

    async fn send(app: &Router, req: Request<Body>) -> (StatusCode, String) {
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    async fn post(app: &Router, path: &str, body: &str) -> (StatusCode, String) {
        send(
            app,
            Request::post(path)
                .body(Body::from(body.to_owned()))
                .unwrap(),
        )
        .await
    }

    async fn get(app: &Router, path: &str) -> (StatusCode, String) {
        send(app, Request::get(path).body(Body::empty()).unwrap()).await
    }

    #[tokio::test]
    async fn a_revision_a_newer_one_replaced_loses_its_plaintext_secret_and_the_current_one_keeps_it(
    ) {
        let (state, _dir) = test_state();
        let app = router(state);
        // The token does not change between the two, so no trial starts.
        assert_eq!(
            post(&app, "/config", &with_token(TOKEN_ONE, false)).await.0,
            StatusCode::OK
        );
        assert!(
            get(&app, "/config/revisions/1").await.1.contains(TOKEN_ONE),
            "still current"
        );
        assert_eq!(
            post(&app, "/config", &with_token(TOKEN_ONE, true)).await.0,
            StatusCode::OK
        );
        let old = get(&app, "/config/revisions/1").await.1;
        assert!(!old.contains(TOKEN_ONE), "{old}");
        assert!(old.contains(wayhouse_config::REDACTED), "{old}");
        assert!(
            get(&app, "/config").await.1.contains(TOKEN_ONE),
            "the current revision is untouched"
        );
    }

    #[tokio::test]
    async fn a_staged_revision_does_not_retire_the_one_before_it() {
        let (state, _dir) = test_state();
        let app = router(state);
        post(&app, "/config", &with_token(TOKEN_ONE, false)).await;
        let (status, _) = post(
            &app,
            "/config?stage=canary&group=eu",
            &with_token(TOKEN_ONE, true),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(get(&app, "/config/revisions/1").await.1.contains(TOKEN_ONE));
    }

    #[tokio::test]
    async fn the_fallback_of_a_trial_keeps_its_secret_until_the_trial_is_confirmed() {
        let (state, _dir) = test_state();
        let app = router(state);
        post(&app, "/config", &with_token(TOKEN_ONE, false)).await;
        // A changed admin token is a lockout risk: it goes on trial, with revision 1 as the way back.
        let (status, body) = post(&app, "/config", &with_token(TOKEN_TWO, false)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            get(&app, "/config/revisions/1").await.1.contains(TOKEN_ONE),
            "needed for the revert"
        );
        assert_eq!(post(&app, "/config/confirm/2", "").await.0, StatusCode::OK);
        let old = get(&app, "/config/revisions/1").await.1;
        assert!(!old.contains(TOKEN_ONE), "{old}");
    }

    #[tokio::test]
    async fn a_rollback_to_a_redacted_revision_is_refused_with_a_clear_message() {
        let (state, _dir) = test_state();
        let app = router(state);
        post(&app, "/config", &with_token(TOKEN_ONE, false)).await;
        post(&app, "/config", &with_token(TOKEN_ONE, true)).await;
        let (status, body) = post(&app, "/config/rollback/1", "").await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(body.contains("redacted"), "{body}");
        assert_eq!(get(&app, "/config").await.0, StatusCode::OK);
        assert!(
            get(&app, "/config").await.1.contains("extra"),
            "nothing was rolled back"
        );
    }

    #[tokio::test]
    async fn a_reverted_trial_leaves_both_older_revisions_scrubbed_and_the_new_one_whole() {
        let (state, _dir) = test_state();
        let app = router(state);
        post(&app, "/config", &with_token(TOKEN_ONE, false)).await;
        post(&app, "/config", &with_token(TOKEN_TWO, false)).await;
        // The trial is given up: the fallback comes back as revision 3.
        let (status, body) = post(&app, "/config/revert", "").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let latest = get(&app, "/config").await.1;
        assert!(latest.contains(TOKEN_ONE), "the revert keeps its secret");
        for old in ["/config/revisions/1", "/config/revisions/2"] {
            let text = get(&app, old).await.1;
            assert!(
                !text.contains(TOKEN_ONE) && !text.contains(TOKEN_TWO),
                "{old}: {text}"
            );
        }
    }

    fn schema_doc(schema: u32) -> Vec<u8> {
        format!("schema_version: {schema}\nsettings:\n  admin:\n    auth_token: \"{TOKEN_ONE}\"\n")
            .into_bytes()
    }

    #[tokio::test]
    async fn the_newest_revision_of_each_schema_stays_whole_for_proxies_on_an_older_one() {
        let (state, _dir) = test_state();
        let r1 = state.apply_revision(schema_doc(1)).unwrap();
        let r2 = state.apply_revision(schema_doc(2)).unwrap();
        let r3 = state.apply_revision(schema_doc(2)).unwrap();
        let text = |r| String::from_utf8(state.store.get(r).unwrap().unwrap()).unwrap();
        assert!(text(r1).contains(TOKEN_ONE), "newest of schema 1");
        assert!(!text(r2).contains(TOKEN_ONE), "replaced by r3");
        assert!(text(r3).contains(TOKEN_ONE));
        // An old-schema proxy still gets something it can start on.
        let (rev, bytes) = state.current_for_group(None, Some(1)).unwrap().unwrap();
        assert_eq!(rev, r1);
        assert!(String::from_utf8(bytes).unwrap().contains(TOKEN_ONE));
        // A newer schema-1 revision takes over, and the old one is scrubbed.
        let r4 = state.apply_revision(schema_doc(1)).unwrap();
        state.apply_revision(schema_doc(2)).unwrap();
        assert!(!text(r1).contains(TOKEN_ONE));
        assert!(text(r4).contains(TOKEN_ONE));
    }

    #[tokio::test]
    async fn catch_up_does_not_send_a_scrubbed_revision() {
        let (state, _dir) = test_state();
        let r1 = state.apply_revision(schema_doc(1)).unwrap();
        let r2 = state.apply_revision(schema_doc(1)).unwrap();
        assert!(!String::from_utf8(state.store.get(r1).unwrap().unwrap())
            .unwrap()
            .contains(TOKEN_ONE));
        let (_updates_tx, updates_rx) = broadcast::channel(8);
        let (tx, mut rx) = mpsc::channel(8);
        tokio::spawn(subscribe_worker(
            state.store.clone(),
            state.stage.clone(),
            None,
            1,
            updates_rx,
            0,
            tx,
        ));
        assert_eq!(rx.recv().await.unwrap().0, r2);
    }
}
