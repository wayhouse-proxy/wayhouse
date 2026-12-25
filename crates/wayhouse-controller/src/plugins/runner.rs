//! Runs enabled plugins on their timer (see
//! `docs/deep-dive/topics/plugin-runtime-in-controller.md`).
//!
//! Each pass over the installs ([`Runner::run_due`]) starts a tick for every enabled install
//! whose approved declaration has `on_timer` and whose interval has elapsed. The first tick
//! comes one full interval after the runner first sees the install (the grace period of the
//! design), so enabling a plugin never runs it in the request. A plugin is compiled on first
//! use through the [`CompilePool`], `init` runs once with its config, and every call runs on
//! the pool, so a slow or busy pool delays or skips ticks and never blocks the runtime.
//!
//! A call returns its [`Effects`]; the runner commits the state writes as one batch that is
//! compare-and-set on the install's state revision, then records the outcome in memory
//! (last result and the last [`MAX_LOG_LINES`] log lines; not replicated, lost on restart).
//!
//! Under HA ([`Runner::new_ha`]) only the Raft leader ticks. A node that is not the leader
//! drops its schedule and loaded plugins, so when it wins an election every install starts
//! over with one full interval of grace (the entries of earlier terms are applied by
//! then, and a plugin never fires the moment a node takes over). A commit is one
//! `PluginState` entry tagged with the term the leader read the state in, so the state
//! machine drops the late result of a deposed leader instead of applying it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use wayhouse_plugin_host::{
    AcmeDnsAnswer, AcmeDnsRequest, CallError, CompilePool, Effects, LogLevel, Plugin, PoolError,
    StateSnapshot, WebhookRequest, WebhookResponse, MAX_TICK_INTERVAL_SECS,
};

use super::secrets::KeyringHandle;
use super::{validate_puts, CommitError, InstallRecord, PluginStore, PluginStoreError};
use crate::ha::{HaHandle, PluginReject, WriteRequest, WriteResponse};

/// Log lines kept per install.
pub const MAX_LOG_LINES: usize = 100;

/// How often [`Runner::spawn`] looks for due ticks.
const SCAN_EVERY: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StatusLog {
    pub level: &'static str,
    pub msg: String,
}

/// What an install's ticks have done so far.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PluginStatus {
    /// Ticks started (including ones that failed or were skipped).
    pub ticks: u64,
    pub last_tick_unix: Option<u64>,
    pub last_ok: Option<bool>,
    pub last_error: Option<String>,
    pub consecutive_failures: u32,
    /// The plugin has published routes but has not ticked successfully for a grace period
    /// (`max(10 x interval, 10 min)`); at twice that its routes are withdrawn.
    pub routes_stale: bool,
    /// Why the plugin is not run on this node (a secret it needs cannot be read here), or
    /// `None`. A held plugin never ticks.
    pub held: Option<String>,
    /// Webhook and event calls that ran (including ones that failed).
    pub hook_calls: u64,
    /// Of those, the ones that failed or whose commit was refused.
    pub hook_failures: u64,
    /// Hooks refused because the install's queue was full.
    pub hooks_dropped: u64,
    pub logs: Vec<StatusLog>,
}

/// Webhook and event calls an install may have pending (running or waiting) at once. A
/// timer tick is never counted: it waits for the install's lock, so the timer always has
/// its slot.
pub const HOOK_QUEUE: usize = 4;

/// A trigger other than the timer.
#[derive(Debug, Clone)]
pub enum Hook {
    Webhook(WebhookRequest),
    AcmeDns(AcmeDnsRequest),
    Event { kind: String, payload: Vec<u8> },
}

/// Why a hook did not run to a committed answer.
#[derive(Debug, PartialEq, Eq)]
pub enum HookError {
    /// No such install, it is disabled, or it did not declare this trigger.
    NotFound,
    /// This node is not the leader (or stopped being it while the call waited).
    NotLeader,
    /// The install's queue is full, or the worker pool has no room.
    QueueFull,
    /// Retry: the plugin is held, or its effects could not be committed.
    Unavailable(String),
    /// The plugin trapped or timed out.
    Failed,
}

/// What a loaded plugin was built from: the module, the caps it runs under and its `init`
/// config. A cached plugin serves a record only while all three still match, so a revoked
/// capability or a changed config is never served from the old instance.
#[derive(PartialEq)]
struct LoadKey {
    sha256: String,
    approved: wayhouse_plugin_host::Capabilities,
    config: serde_json::Value,
}

impl LoadKey {
    fn of(rec: &InstallRecord) -> Self {
        Self {
            sha256: rec.sha256.clone(),
            approved: rec.approved.clone(),
            config: rec.config.clone(),
        }
    }
}

struct Loaded {
    key: LoadKey,
    plugin: Arc<Plugin>,
}

#[derive(Default)]
struct Schedule {
    loaded: HashMap<String, Loaded>,
    next_due: HashMap<String, Instant>,
    /// Installs whose scheduled tick has not finished; the scan starts no second one.
    inflight: std::collections::HashSet<String>,
    /// The term this node has been ticking in as leader (HA); a change resets the schedule.
    led_term: Option<u64>,
    /// When this node took the lead: the route-expiry clock of an install that has not
    /// ticked successfully since (conservative, it delays withdrawal by at most one grace).
    led_since: Option<Instant>,
    /// The last successful tick of each install, for route expiry.
    ok_at: HashMap<String, Instant>,
}

/// How long an install's routes stay published after its last good tick before the status
/// shows `routes_stale`; withdrawal comes at twice that (#290, keep-last-good).
pub fn route_grace(tick_interval_secs: u64) -> Duration {
    Duration::from_secs(
        tick_interval_secs
            .min(MAX_TICK_INTERVAL_SECS)
            .saturating_mul(10)
            .max(600),
    )
}

pub struct Runner {
    store: PluginStore,
    pool: Arc<CompilePool>,
    schedule: tokio::sync::Mutex<Schedule>,
    status: Mutex<HashMap<String, PluginStatus>>,
    /// `Some` under HA: ticks run only while this node leads, and state commits go through Raft.
    ha: Option<Arc<HaHandle>>,
    /// Opens the plugins' secrets; empty on a node without a key.
    keyring: KeyringHandle,
    /// One call at a time per install: ticks, webhooks and events all take its lock, so a
    /// call always reads the state the previous one committed.
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Hooks pending per install, bounded by [`HOOK_QUEUE`].
    pending: Mutex<HashMap<String, usize>>,
    /// The install list and the store version it was read at: a scan re-lists only when
    /// the store's change counter moved.
    listed: Mutex<Option<(u64, Arc<Vec<InstallRecord>>)>>,
    /// Backend health as the proxies report it (leader only; see `backend_health`).
    board: super::backend_health::HealthBoard,
    /// What each proxy says about itself (leader only; see `node_board`).
    nodes: super::node_board::NodeBoard,
    /// Where operator tags live, so `fleet_nodes_get` can put them over a node's own.
    operator_tags: std::sync::OnceLock<crate::ui_data::UiStore>,
}

/// Releases a place in an install's hook queue.
struct Place<'a> {
    runner: &'a Runner,
    id: String,
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        let mut all = self
            .runner
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(n) = all.get_mut(&self.id) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                all.remove(&self.id);
            }
        }
    }
}

fn level_name(level: LogLevel) -> &'static str {
    match level {
        LogLevel::Error => "error",
        LogLevel::Warn => "warn",
        LogLevel::Info => "info",
        LogLevel::Debug => "debug",
    }
}

/// A leader's last quorum acknowledgement counts as recent for this long (the heartbeat is 250 ms).
const QUORUM_FRESH_MS: u64 = 5_000;

fn quorum_fresh(millis_since_ack: Option<u64>) -> bool {
    millis_since_ack.is_some_and(|ms| ms < QUORUM_FRESH_MS)
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The outcome of the load and the call, before it is committed.
enum Outcome {
    Effects(u64, Effects),
    /// The pool had no room: nothing ran, and the tick is retried at the next scan.
    Busy,
    Failed(String),
    /// A secret the plugin needs cannot be read on this node: nothing ran.
    Held(String),
}

const BUSY: &str = "the plugin worker pool is busy; tick skipped and retried";

impl Runner {
    pub fn new(store: PluginStore, pool: Arc<CompilePool>) -> Arc<Self> {
        Self::build(store, pool, None, KeyringHandle::default())
    }

    /// A runner for an HA controller: `store` is the state machine's.
    pub fn new_ha(store: PluginStore, pool: Arc<CompilePool>, ha: Arc<HaHandle>) -> Arc<Self> {
        Self::build(store, pool, Some(ha), KeyringHandle::default())
    }

    /// [`Runner::new`] or [`Runner::new_ha`] with the node's secret keyring, which
    /// plugins that use secret slots are run against.
    pub fn with_keyring(
        store: PluginStore,
        pool: Arc<CompilePool>,
        ha: Option<Arc<HaHandle>>,
        keyring: KeyringHandle,
    ) -> Arc<Self> {
        Self::build(store, pool, ha, keyring)
    }

    fn build(
        store: PluginStore,
        pool: Arc<CompilePool>,
        ha: Option<Arc<HaHandle>>,
        keyring: KeyringHandle,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            pool,
            schedule: tokio::sync::Mutex::new(Schedule::default()),
            status: Mutex::new(HashMap::new()),
            ha,
            keyring,
            locks: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
            listed: Mutex::new(None),
            board: super::backend_health::HealthBoard::default(),
            nodes: super::node_board::NodeBoard::default(),
            operator_tags: std::sync::OnceLock::new(),
        })
    }

    /// Why `rec` must not run on this node, or `None`: every secret slot it approved needs
    /// a value this node can open. A plugin without secret slots is never held.
    pub fn held(&self, rec: &InstallRecord) -> Option<String> {
        for slot in &rec.approved.secrets {
            match self.store.get_secret(&rec.id, &slot.name) {
                Err(e) => return Some(format!("held: {e}")),
                Ok(None) => return Some(format!("held: secret {} unset", slot.name)),
                Ok(Some(stored)) => {
                    if let Some(why) =
                        super::api::unreadable(&self.keyring, &rec.id, &slot.name, &stored.sealed)
                    {
                        return Some(why);
                    }
                }
            }
        }
        None
    }

    /// Where this node ticks. Standalone: `Some(None)`. HA leader: `Some(Some(term))`.
    /// HA follower: `None`.
    fn lead(&self) -> Option<Option<u64>> {
        let Some(ha) = &self.ha else {
            return Some(None);
        };
        let metrics = ha.raft.metrics().borrow().clone();
        (metrics.current_leader == Some(ha.node_id)).then_some(Some(metrics.current_term))
    }

    /// Whether this node leads and a quorum has answered it lately. A partitioned leader still
    /// believes it leads while another node may already have taken over, so the node board
    /// (which a plugin acts on) trusts it only with a recent quorum ack.
    fn leads_with_quorum(&self) -> bool {
        match &self.ha {
            None => true,
            Some(ha) => {
                let m = ha.raft.metrics().borrow().clone();
                m.current_leader == Some(ha.node_id) && quorum_fresh(m.millis_since_quorum_ack)
            }
        }
    }

    /// Scan once a second until the task is dropped.
    pub fn spawn(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut every = tokio::time::interval(SCAN_EVERY);
            // Ticks run detached, so one slow plugin cannot delay the others' scans.
            let mut running = tokio::task::JoinSet::new();
            loop {
                every.tick().await;
                while running.try_join_next().is_some() {}
                self.announce(&self.board.sweep(Instant::now(), unix_now()));
                self.nodes.lead(self.leads_with_quorum(), Instant::now());
                self.nodes.sweep(Instant::now());
                self.scan(Instant::now(), &mut running).await;
            }
        })
    }

    /// Gives the runner the store of the operator's node tags (set once at start).
    pub fn set_operator_tags(&self, ui: crate::ui_data::UiStore) {
        let _ = self.operator_tags.set(ui);
    }

    /// The edge-node board as `fleet_nodes_get` reads it: operator tags over the node's own.
    fn fleet_nodes(&self) -> wayhouse_plugin_host::FleetNodes {
        let now = Instant::now();
        self.nodes.lead(self.leads_with_quorum(), now);
        let snap = self.nodes.snapshot(now, unix_now());
        let operator: std::collections::BTreeMap<String, serde_json::Value> = self
            .operator_tags
            .get()
            .and_then(|ui| ui.list(crate::ui_data::Kind::NodeTags).ok())
            .map(|l| l.into_iter().collect())
            .unwrap_or_default();
        wayhouse_plugin_host::FleetNodes {
            warm: snap.warm,
            as_of: snap.as_of,
            nodes: snap
                .nodes
                .into_iter()
                .map(|v| {
                    let mut tags = v.report.tags;
                    if let Some(over) = operator
                        .get(&v.report.instance)
                        .and_then(|r| r.get("tags"))
                        .and_then(|t| t.as_object())
                    {
                        for (k, val) in over {
                            if let Some(val) = val.as_str() {
                                tags.insert(k.clone(), val.to_string());
                            }
                        }
                    }
                    wayhouse_plugin_host::FleetNode {
                        instance: v.report.instance,
                        region: v.report.region,
                        tags,
                        public_addrs: v.report.public_addrs,
                        ready: v.report.ready,
                        draining: v.report.draining,
                        up: v.up,
                        last_seen: v.last_seen,
                        since: v.since,
                    }
                })
                .collect(),
        }
    }

    /// Takes a proxy's backend-health report; plugins hear about every verdict that changed.
    pub fn report_health(
        self: &Arc<Self>,
        proxy: &str,
        full: bool,
        items: &[(String, bool)],
        node: Option<super::node_board::NodeReport>,
    ) -> Result<(), String> {
        // A refused report is a 400 and the proxy sends it again whole, so a node kept before
        // the backends were refused is harmless.
        let now = Instant::now();
        if let Some(n) = node {
            self.nodes
                .report(n, now, unix_now())
                .map_err(|e| e.to_string())?;
        }
        let changed = self
            .board
            .report(proxy, full, items, now, unix_now())
            .map_err(|e| e.to_string())?;
        self.announce(&changed);
        Ok(())
    }

    /// Sends a `backend_health` event for each change to the plugins whose approved networks
    /// hold the backend. Only the leader holds a board, so only the leader delivers.
    fn announce(self: &Arc<Self>, changed: &[wayhouse_plugin_host::BackendStatus]) {
        for status in changed {
            super::events::deliver_to(
                self,
                &self.store,
                super::events::BACKEND_HEALTH,
                &serde_json::json!({
                    "backend": status.backend, "up": status.up, "since": status.since
                }),
                |rec| {
                    rec.approved
                        .backends
                        .as_ref()
                        .is_some_and(|c| c.covers(&status.backend))
                        && !rec.suspended.contains("backends")
                },
            );
        }
    }

    pub fn status(&self, id: &str) -> Option<PluginStatus> {
        self.lock_status().get(id).cloned()
    }

    fn lock_status(&self) -> std::sync::MutexGuard<'_, HashMap<String, PluginStatus>> {
        self.status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The installs, re-read only when the store changed since the last read. The version is
    /// taken before the read, so a write that lands in between only costs one more read.
    async fn installs(&self) -> Result<Arc<Vec<InstallRecord>>, String> {
        let version = *self.store.watch().borrow();
        let cached = self
            .listed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some((at, list)) = cached {
            if at == version {
                return Ok(list);
            }
        }
        let list = Arc::new(
            self.blocking(|store| store.list().map_err(|e| e.to_string()))
                .await
                .and_then(|r| r)?,
        );
        *self
            .listed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((version, list.clone()));
        Ok(list)
    }

    /// One scheduling pass at `now`: start every due tick and wait for them all.
    pub async fn run_due(self: &Arc<Self>, now: Instant) {
        let mut running = tokio::task::JoinSet::new();
        self.scan(now, &mut running).await;
        while running.join_next().await.is_some() {}
    }

    /// One scheduling pass at `now`: start every due tick into `running` and return without
    /// waiting for them. An install whose previous tick is still in flight is skipped, so
    /// there is one call per install at a time.
    pub async fn scan(self: &Arc<Self>, now: Instant, running: &mut tokio::task::JoinSet<()>) {
        let Some(term) = self.lead() else {
            // Not the leader: forget everything, so a later election starts clean.
            *self.schedule.lock().await = Schedule::default();
            self.lock_status().clear();
            return;
        };
        let installs = match self.installs().await {
            Ok(i) => i,
            Err(e) => {
                tracing::error!(error = %e, "plugin runner could not list installs");
                return;
            }
        };
        let mut due = Vec::new();
        let mut expiring = Vec::new();
        {
            let mut sched = self.schedule.lock().await;
            if sched.led_term != term {
                *sched = Schedule {
                    led_term: term,
                    ..Schedule::default()
                };
            }
            let led_since = *sched.led_since.get_or_insert(now);
            let live = |r: &&InstallRecord| r.enabled && r.approved.triggers.on_timer;
            // A plugin with only a webhook trigger is cached too, so each hook does not
            // compile the module and run `init` again (`on_event` needs `on_timer`).
            let hooked = |r: &&InstallRecord| {
                r.enabled && (r.approved.triggers.on_timer || r.approved.triggers.on_webhook)
            };
            let ids: Vec<&str> = installs
                .iter()
                .filter(live)
                .map(|r| r.id.as_str())
                .collect();
            let cached: Vec<&str> = installs
                .iter()
                .filter(hooked)
                .map(|r| r.id.as_str())
                .collect();
            sched.loaded.retain(|id, _| cached.contains(&id.as_str()));
            sched.next_due.retain(|id, _| ids.contains(&id.as_str()));
            sched.ok_at.retain(|id, _| ids.contains(&id.as_str()));
            for rec in installs.iter().filter(live) {
                let since = sched
                    .ok_at
                    .get(&rec.id)
                    .map_or(led_since, |ok| (*ok).max(led_since));
                expiring.push((rec.clone(), now.saturating_duration_since(since)));
            }
            let all: Vec<&str> = installs.iter().map(|r| r.id.as_str()).collect();
            self.lock_status()
                .retain(|id, _| all.contains(&id.as_str()));
            for rec in installs.iter().filter(live) {
                // Stored records are replicated state, so a value above the parse limit
                // must not be able to overflow `Instant` and abort the controller.
                let secs = rec.approved.tick_interval_secs.min(MAX_TICK_INTERVAL_SECS);
                let interval = Duration::from_secs(secs);
                let Some(first) = now.checked_add(interval) else {
                    tracing::debug!(install = %rec.id, "tick interval overflows the clock; skipped");
                    continue;
                };
                let at = *sched.next_due.entry(rec.id.clone()).or_insert(first);
                if now >= at && !sched.inflight.contains(&rec.id) {
                    if let Some(next) = now.checked_add(interval) {
                        sched.next_due.insert(rec.id.clone(), next);
                    }
                    sched.inflight.insert(rec.id.clone());
                    due.push((rec.clone(), now));
                }
            }
        }
        for (rec, age) in expiring {
            let grace = route_grace(rec.approved.tick_interval_secs);
            if age < grace {
                self.set_stale(&rec.id, false);
                continue;
            }
            if self.set_stale(&rec.id, true) {
                tracing::warn!(
                    install = %rec.id,
                    "plugin has not ticked successfully for {}s; its routes are marked stale",
                    age.as_secs()
                );
            }
            if age >= grace * 2 {
                let this = self.clone();
                let id = rec.id.clone();
                running.spawn(async move { this.withdraw_routes(&id, term).await });
            }
        }
        for (rec, at) in due {
            let this = self.clone();
            running.spawn(async move {
                let id = rec.id.clone();
                // The tick runs in its own task, so a panic in it is caught here: the id
                // leaves `inflight` either way (or that install would never tick again) and
                // the failure is logged.
                let ticking = this.clone();
                if let Err(e) = tokio::spawn(async move { ticking.tick(rec, at, term).await }).await
                {
                    tracing::error!(install = %id, error = %e, "a plugin tick task failed");
                }
                this.schedule.lock().await.inflight.remove(&id);
            });
        }
    }

    /// Sets `routes_stale` for an install that has routes to be stale about; returns whether
    /// it just turned on.
    fn set_stale(&self, id: &str, stale: bool) -> bool {
        let has_routes = stale && self.store.routes(id).is_ok_and(|r| !r.is_empty());
        let mut all = self.lock_status();
        let st = all.entry(id.to_string()).or_default();
        let now = stale && has_routes;
        let turned_on = now && !st.routes_stale;
        st.routes_stale = now;
        turned_on
    }

    /// Takes the routes of an install that stopped ticking out of the overlay. State and
    /// port assignments stay; the next tick that declares routes brings them back.
    async fn withdraw_routes(&self, id: &str, term: Option<u64>) {
        let _turn = self.install_lock(id).await;
        if self.lead() != Some(term) || self.store.routes(id).is_ok_and(|r| r.is_empty()) {
            return;
        }
        let read_id = id.to_string();
        let Ok(Ok((rev, _))) = self
            .blocking(move |store| store.state(&read_id).map_err(|e| e.to_string()))
            .await
        else {
            return;
        };
        let fx = Effects {
            routes: Some(Vec::new()),
            ..Effects::default()
        };
        match self.commit(id, rev, &fx, term).await {
            Ok(()) => tracing::warn!(install = id, "plugin routes withdrawn: no successful tick"),
            Err(e) => tracing::warn!(install = id, error = %e, "could not withdraw stale routes"),
        }
    }

    async fn install_lock(&self, id: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = self
            .locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(id.to_string())
            .or_default()
            .clone();
        lock.lock_owned().await
    }

    fn enter_queue(&self, id: &str) -> Option<Place<'_>> {
        let mut all = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let n = all.entry(id.to_string()).or_insert(0);
        if *n >= HOOK_QUEUE {
            return None;
        }
        *n += 1;
        Some(Place {
            runner: self,
            id: id.to_string(),
        })
    }

    async fn tick(self: Arc<Self>, rec: InstallRecord, at: Instant, term: Option<u64>) {
        let _turn = self.install_lock(&rec.id).await;
        // Leadership may have moved while this tick waited for its turn; same check as
        // `run_hook`, so a deposed node does not run the guest's external effects.
        if self.lead() != Some(term) {
            return;
        }
        // The record the scan captured may be stale after the wait (disabled, `http`
        // suspended, approval edited); run on what is stored now, like `run_hook_effects`.
        let rec = match self.store.get(&rec.id) {
            Ok(Some(now)) if now.enabled && now.approved.triggers.on_timer => now,
            _ => return,
        };
        let outcome = self.call(&rec, term).await;
        if matches!(outcome, Outcome::Busy) {
            // Retry at the next scan instead of waiting a whole interval, so the
            // installs that lose the race for pool room do not lose it every round.
            self.schedule
                .lock()
                .await
                .next_due
                .insert(rec.id.clone(), at);
        }
        self.finish(&rec.id, outcome, term).await;
    }

    /// Load (and `init`) if needed, then run `on_timer`, all on the pool.
    async fn call(&self, rec: &InstallRecord, term: Option<u64>) -> Outcome {
        self.invoke(rec, term, Box::new(wayhouse_plugin_host::Plugin::on_timer))
            .await
    }

    /// Load (and `init`) if needed, then run `f` against the plugin and its state.
    async fn invoke(&self, rec: &InstallRecord, term: Option<u64>, f: CallFn) -> Outcome {
        if let Some(why) = self.held(rec) {
            return Outcome::Held(why);
        }
        let cached = {
            let sched = self.schedule.lock().await;
            sched
                .loaded
                .get(&rec.id)
                .filter(|l| l.key == LoadKey::of(rec))
                .map(|l| l.plugin.clone())
        };
        let plugin = match cached {
            Some(p) => p,
            None => match self.load_and_init(rec, term).await {
                Ok(p) => p,
                Err(Fail::Busy) => return Outcome::Busy,
                Err(Fail::Other(why)) => return Outcome::Failed(why),
            },
        };
        // Not part of `LoadKey`: suspending or resuming must not reload (and re-`init`) the plugin.
        plugin.set_suspended(rec.suspended.iter().cloned());
        let read_id = rec.id.clone();
        let (rev, snapshot) = match self
            .blocking(move |store| store.state(&read_id).map_err(|e| e.to_string()))
            .await
            .and_then(|r| r)
        {
            Ok(s) => s,
            Err(e) => return Outcome::Failed(e),
        };
        if rec.approved.backends.is_some() {
            plugin.set_backend_status(self.board.snapshot());
        }
        if rec.approved.fleet_nodes.is_some() {
            plugin.set_fleet_nodes(Arc::new(self.fleet_nodes()));
        }
        if rec.approved.port_routes.is_some() {
            match self.store.port_routes(&rec.id) {
                Ok(table) => plugin.set_port_assignments(Arc::new(
                    table
                        .iter()
                        .filter_map(|a| a.port.map(|p| (a.key.clone(), p)))
                        .collect(),
                )),
                Err(e) => return Outcome::Failed(e.to_string()),
            }
        }
        let pool = self.pool.clone();
        let result =
            tokio::task::spawn_blocking(move || pool.call(move || f(&plugin, &snapshot))).await;
        match flatten(result) {
            Ok(fx) => Outcome::Effects(rev, fx),
            Err(Fail::Busy) => Outcome::Busy,
            Err(Fail::Other(why)) => Outcome::Failed(why),
        }
    }

    async fn load_and_init(
        &self,
        rec: &InstallRecord,
        term: Option<u64>,
    ) -> Result<Arc<Plugin>, Fail> {
        let bytes = self
            .store
            .get_blob(&rec.sha256)
            .map_err(|e| Fail::other(e.to_string()))?
            .ok_or_else(|| {
                Fail::other(if self.ha.is_some() {
                    // The catch-up loop fetches it from a peer; the next tick finds it.
                    "this node does not hold the module bytes yet; it is being fetched from a peer"
                } else {
                    "the module is no longer stored"
                })
            })?;
        let pool = self.pool.clone();
        let approved = rec.approved.clone();
        let config = rec.config.clone();
        let loaded =
            tokio::task::spawn_blocking(move || pool.load_with_config(bytes, approved, config))
                .await
                .map_err(|e| Fail::other(e.to_string()))?;
        let mut plugin = loaded.map_err(|e| match e {
            PoolError::Busy => Fail::Busy,
            e => Fail::other(e.to_string()),
        })?;
        if let Some(engine) = super::net::engine_for(
            rec,
            &self.store,
            &self.keyring,
            tokio::runtime::Handle::current(),
        )
        .map_err(Fail::other)?
        {
            plugin = plugin.with_http(engine);
        }
        plugin.set_suspended(rec.suspended.iter().cloned());
        let plugin = Arc::new(plugin);
        let read_id = rec.id.clone();
        let (rev, snapshot) = self
            .blocking(move |store| store.state(&read_id).map_err(|e| e.to_string()))
            .await
            .and_then(|r| r)
            .map_err(Fail::other)?;
        let config = serde_json::to_vec(&rec.config).map_err(|e| Fail::other(e.to_string()))?;
        let (p, pool) = (plugin.clone(), self.pool.clone());
        let fx = flatten(
            tokio::task::spawn_blocking(move || pool.call(move || p.init(&config, &snapshot)))
                .await,
        )
        .map_err(|e| match e {
            Fail::Busy => Fail::Busy,
            Fail::Other(e) => Fail::other(format!("init failed: {e}")),
        })?;
        self.commit(&rec.id, rev, &fx, term)
            .await
            .map_err(Fail::Other)?;
        self.record_logs(&rec.id, &fx);
        self.schedule.lock().await.loaded.insert(
            rec.id.clone(),
            Loaded {
                key: LoadKey::of(rec),
                plugin: plugin.clone(),
            },
        );
        Ok(plugin)
    }

    /// Runs a store call on the blocking pool: reads, scans and flushed writes must not
    /// occupy the async workers (#274).
    async fn blocking<T: Send + 'static>(
        &self,
        f: impl FnOnce(PluginStore) -> T + Send + 'static,
    ) -> Result<T, String> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || f(store))
            .await
            .map_err(|e| e.to_string())
    }

    /// Commit a call's state writes: locally, or under HA as one `PluginState` entry
    /// tagged with `term`.
    async fn commit(
        &self,
        id: &str,
        rev: u64,
        fx: &Effects,
        term: Option<u64>,
    ) -> Result<(), String> {
        // A route set equal to the stored one is not worth a log entry.
        let routes = match &fx.routes {
            Some(set) if self.store.routes(id).map_err(|e| e.to_string())? != *set => {
                Some(set.clone())
            }
            _ => None,
        };
        // So is a port route set whose entries are all placed already (an unplaced entry is
        // retried only while the ports have room again).
        let port_routes = match &fx.port_routes {
            Some(set) if self.port_set_changed(id, set).map_err(|e| e.to_string())? => {
                Some(set.clone())
            }
            _ => None,
        };
        if fx.state_puts.is_empty() && routes.is_none() && port_routes.is_none() {
            return Ok(());
        }
        let stale = || "the state changed during the call; its writes were dropped".to_string();
        let (Some(ha), Some(term)) = (&self.ha, term) else {
            // A sled-style write with a flush (an fsync) holds the store's write mutex, so it
            // runs off the async workers.
            let (id, puts) = (id.to_string(), fx.state_puts.clone());
            let written = self
                .blocking(move |store| {
                    store.commit_state_full(
                        &id,
                        rev,
                        &puts,
                        routes.as_deref(),
                        port_routes.as_deref(),
                        unix_now(),
                    )
                })
                .await?;
            return match written {
                Ok(_) => Ok(()),
                Err(CommitError::Stale) => Err(stale()),
                Err(e) => Err(e.to_string()),
            };
        };
        validate_puts(&fx.state_puts)?;
        if port_routes.is_some() {
            // A replica that predates port routes would not decode the entry the same way.
            super::peer::check_support(ha).await?;
        }
        let entry = WriteRequest::PluginState {
            id: id.to_string(),
            expected_rev: rev,
            term,
            puts: fx.state_puts.clone(),
            routes,
            port_routes,
            now: unix_now(),
        };
        match ha.raft.client_write(entry).await {
            Ok(done) => match done.data {
                WriteResponse::PluginApplied(_) => Ok(()),
                WriteResponse::PluginRejected(PluginReject::Stale) => Err(stale()),
                WriteResponse::PluginRejected(PluginReject::WrongTerm) => Err(
                    "this node stopped leading during the call; its writes were dropped"
                        .to_string(),
                ),
                WriteResponse::PluginRejected(PluginReject::NoSuchInstall) => {
                    Err("the install was removed during the call".to_string())
                }
                other => Err(format!("the state machine refused the commit: {other:?}")),
            },
            Err(e) => Err(format!("could not commit the state through raft: {e}")),
        }
    }

    /// Whether `set` needs a commit: it differs from the placed table, an entry holds a port
    /// that is no longer approved, or one still waits for a port and there is room again.
    fn port_set_changed(
        &self,
        id: &str,
        set: &[wayhouse_plugin_host::PortRouteEntry],
    ) -> Result<bool, PluginStoreError> {
        let table = self.store.port_routes(id)?;
        let mut declared: Vec<_> = set.iter().map(|e| (&e.key, &e.backend, e.proto)).collect();
        declared.sort();
        let mut placed: Vec<_> = table
            .iter()
            .map(|a| (&a.key, &a.backend, a.proto))
            .collect();
        placed.sort();
        let approved = self.store.get(id)?.and_then(|rec| rec.approved.port_routes);
        if declared != placed || approved.is_some_and(|cap| table.iter().any(|a| !a.within(&cap))) {
            return Ok(true);
        }
        if table.iter().all(|a| a.port.is_some()) {
            return Ok(false);
        }
        self.store.port_range_has_room(id)
    }

    /// Runs a webhook or event call for `id` and commits its effects, so the answer a webhook
    /// returns is for state that was committed. Only the leader runs hooks.
    pub async fn run_hook(
        self: &Arc<Self>,
        id: &str,
        hook: Hook,
    ) -> Result<Option<WebhookResponse>, HookError> {
        Ok(self.run_hook_effects(id, hook).await?.webhook)
    }

    /// Asks the DNS-provider plugin `id` to set or remove one ACME TXT record and returns
    /// what it reported; `None` when it returned without answering (the caller treats that
    /// as a failure).
    pub async fn run_acme_dns(
        self: &Arc<Self>,
        id: &str,
        request: AcmeDnsRequest,
    ) -> Result<Option<AcmeDnsAnswer>, HookError> {
        Ok(self
            .run_hook_effects(id, Hook::AcmeDns(request))
            .await?
            .acme_dns)
    }

    /// In a task of its own: a caller that goes away (a webhook sender, a timeout) must not
    /// free the install's turn or drop the commit while the guest still runs.
    async fn run_hook_effects(
        self: &Arc<Self>,
        id: &str,
        hook: Hook,
    ) -> Result<Effects, HookError> {
        let (runner, id) = (self.clone(), id.to_string());
        tokio::spawn(async move { runner.run_hook_to_end(&id, hook).await })
            .await
            .unwrap_or_else(|e| Err(HookError::Unavailable(e.to_string())))
    }

    async fn run_hook_to_end(&self, id: &str, hook: Hook) -> Result<Effects, HookError> {
        let Some(term) = self.lead() else {
            return Err(HookError::NotLeader);
        };
        let eligible = |rec: &InstallRecord| {
            rec.enabled
                && match &hook {
                    Hook::Webhook(_) => rec.approved.triggers.on_webhook && rec.webhook.is_some(),
                    Hook::AcmeDns(_) => rec.approved.triggers.on_acme_dns,
                    Hook::Event { kind, .. } => rec.approved.triggers.on_event.contains(kind),
                }
        };
        match self.store.get(id) {
            Ok(Some(rec)) if eligible(&rec) => {}
            Ok(_) => return Err(HookError::NotFound),
            Err(e) => return Err(HookError::Unavailable(e.to_string())),
        }
        let Some(_place) = self.enter_queue(id) else {
            let mut all = self.lock_status();
            all.entry(id.to_string()).or_default().hooks_dropped += 1;
            return Err(HookError::QueueFull);
        };
        let _turn = self.install_lock(id).await;
        // Leadership and the record may have changed while this call waited its turn.
        if self.lead() != Some(term) {
            return Err(HookError::NotLeader);
        }
        let rec = match self.store.get(id) {
            Ok(Some(rec)) if eligible(&rec) => rec,
            Ok(_) => return Err(HookError::NotFound),
            Err(e) => return Err(HookError::Unavailable(e.to_string())),
        };
        let call: CallFn = match hook {
            Hook::Webhook(req) => Box::new(move |p, s| p.on_webhook(s, &req)),
            Hook::AcmeDns(req) => Box::new(move |p, s| p.on_acme_dns(s, &req)),
            Hook::Event { kind, payload } => Box::new(move |p, s| p.on_event(s, &kind, &payload)),
        };
        let counted = |failed: bool| {
            let mut all = self.lock_status();
            let st = all.entry(id.to_string()).or_default();
            st.hook_calls += 1;
            st.hook_failures += u64::from(failed);
        };
        match self.invoke(&rec, term, call).await {
            Outcome::Effects(rev, fx) => {
                self.record_logs(id, &fx);
                match self.commit(id, rev, &fx, term).await {
                    Ok(()) => {
                        counted(false);
                        Ok(fx)
                    }
                    Err(why) => {
                        counted(true);
                        Err(HookError::Unavailable(why))
                    }
                }
            }
            Outcome::Busy => Err(HookError::QueueFull),
            Outcome::Held(why) => Err(HookError::Unavailable(why)),
            Outcome::Failed(why) => {
                tracing::warn!(install = id, error = %why, "plugin hook failed");
                counted(true);
                let mut all = self.lock_status();
                all.entry(id.to_string()).or_default().last_error = Some(why);
                Err(HookError::Failed)
            }
        }
    }

    fn record_logs(&self, id: &str, fx: &Effects) {
        let mut all = self.lock_status();
        let st = all.entry(id.to_string()).or_default();
        st.logs.extend(fx.logs.iter().map(|l| StatusLog {
            level: level_name(l.level),
            msg: l.msg.clone(),
        }));
        let extra = st.logs.len().saturating_sub(MAX_LOG_LINES);
        st.logs.drain(..extra);
    }

    /// Commit a finished call's effects and record the result.
    async fn finish(&self, id: &str, outcome: Outcome, term: Option<u64>) {
        let result = match outcome {
            Outcome::Effects(rev, fx) => {
                self.record_logs(id, &fx);
                self.commit(id, rev, &fx, term).await
            }
            Outcome::Busy => Err(BUSY.to_string()),
            Outcome::Failed(why) => Err(why),
            Outcome::Held(why) => {
                // Nothing ran: not a tick, so the count and the failure streak stay.
                tracing::warn!(install = id, %why, "plugin held, not run");
                let mut all = self.lock_status();
                let st = all.entry(id.to_string()).or_default();
                st.held = Some(why.clone());
                st.last_error = Some(why);
                return;
            }
        };
        if result.is_ok() {
            self.schedule
                .lock()
                .await
                .ok_at
                .insert(id.to_string(), Instant::now());
        }
        let mut all = self.lock_status();
        let st = all.entry(id.to_string()).or_default();
        st.held = None;
        st.ticks += 1;
        st.last_tick_unix = Some(unix_now());
        match result {
            Ok(()) => {
                st.routes_stale = false;
                st.last_ok = Some(true);
                st.last_error = None;
                st.consecutive_failures = 0;
            }
            Err(why) => {
                tracing::warn!(install = id, error = %why, "plugin tick failed");
                st.last_ok = Some(false);
                st.last_error = Some(why);
                st.consecutive_failures = st.consecutive_failures.saturating_add(1);
            }
        }
    }
}

type CallFn =
    Box<dyn FnOnce(&Plugin, &StateSnapshot) -> Result<Effects, CallError> + Send + 'static>;

/// Why a load or call did not produce effects.
enum Fail {
    Busy,
    Other(String),
}

impl Fail {
    fn other(why: impl Into<String>) -> Self {
        Self::Other(why.into())
    }
}

fn flatten(
    joined: Result<Result<Result<Effects, CallError>, PoolError>, tokio::task::JoinError>,
) -> Result<Effects, Fail> {
    match joined {
        Ok(Ok(Ok(fx))) => Ok(fx),
        Ok(Ok(Err(e))) => Err(Fail::other(e.to_string())),
        Ok(Err(PoolError::Busy)) => Err(Fail::Busy),
        Ok(Err(e)) => Err(Fail::other(e.to_string())),
        Err(e) => Err(Fail::other(e.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    use wayhouse_plugin_host::{inspect, Limits, PluginHost};

    const ABI: &str = "\\00\\00\\04\\00";
    const TIMER: &str = r#"{"triggers":{"on_timer":true},"tick_interval_secs":30,"log":true,"state":{"max_bytes":64}}"#;
    const NO_TIMER: &str = r#"{"log":true}"#;

    fn guest(caps: &str, funcs: &str) -> Vec<u8> {
        guest_with_abi(ABI, caps, funcs)
    }

    fn guest_with_abi(abi: &str, caps: &str, funcs: &str) -> Vec<u8> {
        let caps = caps.replace('\\', "\\\\").replace('"', "\\\"");
        let src = format!(
            r#"(module
  (@custom "wayhouse.plugin-abi" "{abi}")
  (@custom "wayhouse.plugin-caps" "{caps}")
  (import "wayhouse" "log" (func $log (param i32 i32 i32)))
  (import "wayhouse" "state_get" (func $get (param i32 i32 i32 i32) (result i32)))
  (import "wayhouse" "state_put" (func $put (param i32 i32 i32 i32) (result i32)))
  (import "wayhouse" "routes_set" (func $rs (param i32 i32) (result i32)))
  (import "wayhouse" "port_routes_set" (func $prs (param i32 i32) (result i32)))
  (import "wayhouse" "port_routes_get" (func $prg (param i32 i32) (result i32)))
  (import "wayhouse" "webhook_respond" (func $respond (param i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "hello")
  (data (i32.const 16) "n")
  (global $bump (mut i32) (i32.const 1024))
  (func (export "alloc") (param i32) (result i32)
    (local $p i32)
    (local.set $p (global.get $bump))
    (global.set $bump (i32.add (global.get $bump) (local.get 0)))
    (local.get $p))
  {funcs})"#
        );
        wat::parse_str(src).unwrap()
    }

    /// Adds one to the byte under key `n` and logs "hello" at each tick.
    fn counter() -> Vec<u8> {
        guest(
            TIMER,
            r#"(func (export "init") (param i32 i32))
               (func (export "on_timer")
                 (call $log (i32.const 2) (i32.const 0) (i32.const 5))
                 (drop (call $get (i32.const 16) (i32.const 1) (i32.const 100) (i32.const 1)))
                 (i32.store8 (i32.const 100)
                   (i32.add (i32.load8_u (i32.const 100)) (i32.const 1)))
                 (drop (call $put (i32.const 16) (i32.const 1) (i32.const 100) (i32.const 1))))"#,
        )
    }

    fn fixture(workers: usize, queue: usize) -> (Arc<Runner>, PluginStore, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::kv::Db::open(dir.path()).unwrap();
        let store = PluginStore::open(&db).unwrap();
        let host = Arc::new(PluginHost::new(Limits::default()).unwrap());
        let pool =
            Arc::new(CompilePool::new(host, workers, queue, Duration::from_secs(10)).unwrap());
        (Runner::new(store.clone(), pool), store, dir)
    }

    fn install(store: &PluginStore, id: &str, module: &[u8]) {
        install_approved(store, id, module, inspect(module).unwrap().caps);
    }

    fn install_approved(
        store: &PluginStore,
        id: &str,
        module: &[u8],
        approved: wayhouse_plugin_host::Capabilities,
    ) {
        let sha = format!("{id:0>64}");
        store.put_blob(&sha, module).unwrap();
        store
            .create(&InstallRecord {
                id: id.into(),
                name: "demo".into(),
                sha256: sha,
                size: module.len(),
                approved,
                config: serde_json::json!({}),
                enabled: true,
                created_at: 1,
                created_by: None,
                webhook: None,
                suspended: std::collections::BTreeSet::default(),
            })
            .unwrap();
    }

    fn counter_value(store: &PluginStore, id: &str) -> Option<u8> {
        store.state(id).unwrap().1.get("n").map(|v| v[0])
    }

    fn secs(t0: Instant, s: u64) -> Instant {
        t0 + Duration::from_secs(s)
    }

    #[tokio::test]
    async fn ticks_once_per_interval_and_keeps_state() {
        let (r, store, _d) = fixture(1, 4);
        install(&store, "a", &counter());
        let t0 = Instant::now();
        r.run_due(t0).await;
        assert_eq!(
            counter_value(&store, "a"),
            None,
            "first tick is one interval later"
        );
        r.run_due(secs(t0, 29)).await;
        assert_eq!(counter_value(&store, "a"), None);
        r.run_due(secs(t0, 30)).await;
        assert_eq!(counter_value(&store, "a"), Some(1));
        r.run_due(secs(t0, 31)).await;
        assert_eq!(counter_value(&store, "a"), Some(1), "not due again yet");
        r.run_due(secs(t0, 60)).await;
        assert_eq!(counter_value(&store, "a"), Some(2));
        let st = r.status("a").unwrap();
        assert_eq!(
            (st.ticks, st.last_ok, st.consecutive_failures),
            (2, Some(true), 0)
        );
        assert!(st
            .logs
            .iter()
            .all(|l| l.msg == "hello" && l.level == "info"));
        assert_eq!(st.logs.len(), 2);
    }

    #[tokio::test]
    async fn a_disabled_install_is_not_ticked_and_waits_again_when_enabled() {
        let (r, store, _d) = fixture(1, 4);
        install(&store, "a", &counter());
        let t0 = Instant::now();
        r.run_due(t0).await;
        store.set_enabled("a", false).unwrap();
        r.run_due(secs(t0, 60)).await;
        assert_eq!(counter_value(&store, "a"), None);
        store.set_enabled("a", true).unwrap();
        r.run_due(secs(t0, 61)).await;
        assert_eq!(
            counter_value(&store, "a"),
            None,
            "re-enabling restarts the grace period"
        );
        r.run_due(secs(t0, 91)).await;
        assert_eq!(counter_value(&store, "a"), Some(1));
    }

    #[tokio::test]
    async fn a_plugin_without_on_timer_is_never_ticked() {
        let (r, store, _d) = fixture(1, 4);
        install(
            &store,
            "a",
            &guest(NO_TIMER, r#"(func (export "init") (param i32 i32))"#),
        );
        let t0 = Instant::now();
        r.run_due(t0).await;
        r.run_due(secs(t0, 1000)).await;
        assert!(r.status("a").is_none());
    }

    #[tokio::test]
    async fn a_trapping_plugin_keeps_its_state_and_ticks_again_next_interval() {
        let (r, store, _d) = fixture(1, 4);
        install(
            &store,
            "a",
            &guest(
                TIMER,
                r#"(func (export "init") (param i32 i32))
                   (func (export "on_timer")
                     (drop (call $put (i32.const 16) (i32.const 1) (i32.const 0) (i32.const 1)))
                     unreachable)"#,
            ),
        );
        let t0 = Instant::now();
        r.run_due(t0).await;
        r.run_due(secs(t0, 30)).await;
        let st = r.status("a").unwrap();
        assert_eq!(
            (st.last_ok, st.consecutive_failures, st.ticks),
            (Some(false), 1, 1)
        );
        assert!(st.last_error.as_deref().is_some_and(|e| e.contains("trap")));
        assert!(
            store.state("a").unwrap().1.is_empty(),
            "a failed call commits nothing"
        );
        r.run_due(secs(t0, 45)).await;
        assert_eq!(r.status("a").unwrap().ticks, 1, "no hot loop");
        r.run_due(secs(t0, 60)).await;
        assert_eq!(r.status("a").unwrap().consecutive_failures, 2);
    }

    #[tokio::test]
    async fn an_installed_abi_0_1_plugin_shows_the_abi_error_and_does_not_run() {
        // What a 0.3 upgrade does to a blob stored under ABI 0.1 (docs/migrating.md).
        let (r, store, _d) = fixture(1, 4);
        let module = guest_with_abi(
            "\\00\\00\\01\\00",
            TIMER,
            r#"(func (export "init") (param i32 i32))
                   (func (export "on_timer") (drop (call $put (i32.const 16) (i32.const 1) (i32.const 0) (i32.const 1))))"#,
        );
        let approved = wayhouse_plugin_host::Capabilities::parse(TIMER.as_bytes()).unwrap();
        install_approved(&store, "old", &module, approved);
        let t0 = Instant::now();
        r.run_due(t0).await;
        r.run_due(secs(t0, 30)).await;
        let st = r.status("old").unwrap();
        assert_eq!(st.last_ok, Some(false), "{st:?}");
        assert!(
            st.last_error
                .as_deref()
                .is_some_and(|e| e.to_lowercase().contains("abi")),
            "{:?}",
            st.last_error
        );
        assert!(
            store.state("old").unwrap().1.is_empty(),
            "the module never ran"
        );
    }

    #[tokio::test]
    async fn deleting_an_install_stops_it_and_drops_its_state_and_status() {
        let (r, store, _d) = fixture(1, 4);
        install(&store, "a", &counter());
        let t0 = Instant::now();
        r.run_due(t0).await;
        r.run_due(secs(t0, 30)).await;
        assert!(r.status("a").is_some());
        store.delete("a").unwrap();
        r.run_due(secs(t0, 60)).await;
        assert!(r.status("a").is_none());
        assert_eq!(store.state("a").unwrap().0, 0);
    }

    #[tokio::test]
    async fn a_commit_made_stale_is_dropped_and_reported() {
        let (r, store, _d) = fixture(1, 4);
        install(&store, "a", &counter());
        store
            .commit_state("a", 0, &BTreeMap::from([("n".to_string(), vec![7])]))
            .unwrap();
        // A call that read revision 0 finishes after the state moved to revision 1.
        let fx = Effects {
            state_puts: BTreeMap::from([("n".to_string(), vec![9])]),
            ..Effects::default()
        };
        r.finish("a", Outcome::Effects(0, fx), None).await;
        assert_eq!(counter_value(&store, "a"), Some(7));
        let st = r.status("a").unwrap();
        assert_eq!(st.last_ok, Some(false));
        assert!(st.last_error.unwrap().contains("changed"));
    }

    #[tokio::test]
    async fn a_busy_pool_skips_the_tick_and_says_so() {
        // One worker and no queue: while the worker is held, every submission is Busy.
        let (r, store, _d) = fixture(1, 0);
        install(&store, "a", &counter());
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let pool = r.pool.clone();
        let hold = std::thread::spawn(move || loop {
            // A pool with no queue accepts a job only while a worker is parked waiting for
            // one, which a loaded machine may not have reached yet: offer it again until
            // the worker takes it (a rejected offer never ran, so it never signalled).
            let (started_tx, release_rx) = (started_tx.clone(), release_rx.clone());
            let held = pool.call(move || {
                started_tx.send(()).unwrap();
                let _ = release_rx.lock().unwrap().recv();
            });
            match held {
                Err(PoolError::Busy) => std::thread::yield_now(),
                other => break other,
            }
        });
        started_rx.recv().unwrap();
        let t0 = Instant::now();
        r.run_due(t0).await;
        r.run_due(secs(t0, 30)).await;
        let st = r.status("a").unwrap();
        assert_eq!(st.last_ok, Some(false));
        assert!(st.last_error.unwrap().contains("busy"));
        assert_eq!(counter_value(&store, "a"), None);
        release_tx.send(()).unwrap();
        hold.join().unwrap().unwrap();
    }

    #[tokio::test]
    async fn installs_that_lose_the_race_for_pool_room_run_at_the_next_scan() {
        // More installs due together than one worker and one queue slot can take.
        let (r, store, _d) = fixture(1, 1);
        let ids = ["a", "b", "c", "d", "e", "f"];
        for id in ids {
            install(&store, id, &counter());
        }
        let t0 = Instant::now();
        r.run_due(t0).await;
        let mut rounds = 0;
        while ids.iter().any(|id| counter_value(&store, id).is_none()) {
            rounds += 1;
            assert!(rounds <= 40, "an install is starved");
            r.run_due(secs(t0, 30 + rounds)).await;
        }
        // All of them ticked well before a second interval (30 s) elapsed.
        assert!(rounds < 30, "{rounds} rounds");
        assert!(ids.iter().all(|id| counter_value(&store, id) == Some(1)));
    }

    // ---- under HA (a single-node Raft group that leads itself) ----

    async fn ha_fixture() -> (Arc<Runner>, PluginStore, Arc<HaHandle>, tempfile::TempDir) {
        let (handle, _cluster, store, dir) =
            crate::ha::test_support::single_node_with_plugins(1, "127.0.0.1:1").await;
        let host = Arc::new(PluginHost::new(Limits::default()).unwrap());
        let pool = Arc::new(CompilePool::new(host, 1, 4, Duration::from_secs(10)).unwrap());
        (
            Runner::new_ha(store.clone(), pool, handle.clone()),
            store,
            handle,
            dir,
        )
    }

    async fn ha_install(store: &PluginStore, handle: &HaHandle, id: &str, module: &[u8]) {
        let sha = format!("{:0>64}", id);
        store.put_blob(&sha, module).unwrap();
        let record = InstallRecord {
            id: id.into(),
            name: "demo".into(),
            sha256: sha,
            size: module.len(),
            approved: inspect(module).unwrap().caps,
            config: serde_json::json!({}),
            enabled: true,
            created_at: 1,
            created_by: None,
            webhook: None,
            suspended: std::collections::BTreeSet::default(),
        };
        let done = handle
            .raft
            .client_write(WriteRequest::PluginInstall(record))
            .await
            .unwrap();
        assert_eq!(done.data, WriteResponse::PluginApplied(None));
    }

    const HA_ID: &str = "00000000000000a1";

    #[tokio::test]
    async fn the_ha_leader_ticks_after_the_grace_period_and_commits_through_raft() {
        let (r, store, handle, _d) = ha_fixture().await;
        ha_install(&store, &handle, HA_ID, &counter()).await;
        let t0 = Instant::now();
        r.run_due(t0).await;
        assert_eq!(
            counter_value(&store, HA_ID),
            None,
            "a full interval of grace"
        );
        r.run_due(secs(t0, 30)).await;
        assert_eq!(counter_value(&store, HA_ID), Some(1));
        assert_eq!(
            store.state(HA_ID).unwrap().0,
            1,
            "committed as a raft entry"
        );
        r.run_due(secs(t0, 60)).await;
        assert_eq!(counter_value(&store, HA_ID), Some(2));
        let st = r.status(HA_ID).unwrap();
        assert_eq!((st.ticks, st.last_ok), (2, Some(true)));
    }

    #[tokio::test]
    async fn a_commit_tagged_with_another_term_is_dropped_by_the_state_machine() {
        let (r, store, handle, _d) = ha_fixture().await;
        ha_install(&store, &handle, HA_ID, &counter()).await;
        let fx = Effects {
            state_puts: BTreeMap::from([("n".to_string(), vec![9])]),
            ..Effects::default()
        };
        let leading = handle.raft.metrics().borrow().current_term;
        // A deposed leader's late result: its term is not the one the entry lands in.
        let again = Effects {
            state_puts: fx.state_puts.clone(),
            ..Effects::default()
        };
        r.finish(HA_ID, Outcome::Effects(0, fx), Some(leading + 1))
            .await;
        assert_eq!(counter_value(&store, HA_ID), None);
        let st = r.status(HA_ID).unwrap();
        assert_eq!(st.last_ok, Some(false));
        assert!(st.last_error.unwrap().contains("stopped leading"));
        // The same result in the current term lands.
        r.finish(HA_ID, Outcome::Effects(0, again), Some(leading))
            .await;
        assert_eq!(counter_value(&store, HA_ID), Some(9));
    }

    #[tokio::test]
    async fn oversized_state_writes_are_refused_before_they_reach_the_log() {
        let (r, store, handle, _d) = ha_fixture().await;
        ha_install(&store, &handle, HA_ID, &counter()).await;
        let fx = Effects {
            state_puts: BTreeMap::from([(
                "n".to_string(),
                vec![0; wayhouse_plugin_host::MAX_STATE_BYTES + 1],
            )]),
            ..Effects::default()
        };
        let term = handle.raft.metrics().borrow().current_term;
        let before = handle.raft.metrics().borrow().last_log_index;
        r.finish(HA_ID, Outcome::Effects(0, fx), Some(term)).await;
        assert!(r
            .status(HA_ID)
            .unwrap()
            .last_error
            .unwrap()
            .contains("over"));
        assert_eq!(handle.raft.metrics().borrow().last_log_index, before);
    }
    const SECRET_TIMER: &str = r#"{"triggers":{"on_timer":true},"tick_interval_secs":30,"log":true,"state":{"max_bytes":64},"http":{"hosts":[{"host":"panel.example"}]},"secrets":[{"name":"PANEL_TOKEN","hosts":["panel.example"]}]}"#;
    const KEY_A: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
    const KEY_B: &str = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";

    fn counter_with_secret() -> Vec<u8> {
        guest(
            SECRET_TIMER,
            r#"(func (export "init") (param i32 i32))
               (func (export "on_timer")
                 (drop (call $get (i32.const 16) (i32.const 1) (i32.const 100) (i32.const 1)))
                 (i32.store8 (i32.const 100)
                   (i32.add (i32.load8_u (i32.const 100)) (i32.const 1)))
                 (drop (call $put (i32.const 16) (i32.const 1) (i32.const 100) (i32.const 1))))"#,
        )
    }

    fn runner_with(store: &PluginStore, keys: &str) -> Arc<Runner> {
        let host = Arc::new(PluginHost::new(Limits::default()).unwrap());
        let pool = Arc::new(CompilePool::new(host, 1, 4, Duration::from_secs(10)).unwrap());
        let ring = super::super::secrets::Keyring::parse(keys).unwrap();
        Runner::with_keyring(store.clone(), pool, None, KeyringHandle::new(ring))
    }

    #[tokio::test]
    async fn a_plugin_whose_secret_this_node_cannot_use_is_held_while_others_run() {
        let (_r, store, _d) = fixture(1, 4);
        install(&store, "a", &counter());
        install(&store, "b", &counter_with_secret());
        let ring_a = super::super::secrets::Keyring::parse(KEY_A).unwrap();
        let sealed = ring_a
            .seal("b", "PANEL_TOKEN", b"sixteen-byte-secret!")
            .unwrap();
        // Unset secret: held, the other plugin runs.
        let r = runner_with(&store, KEY_A);
        let t0 = Instant::now();
        r.run_due(t0).await;
        r.run_due(secs(t0, 30)).await;
        assert_eq!(counter_value(&store, "a"), Some(1));
        assert_eq!(counter_value(&store, "b"), None);
        let st = r.status("b").unwrap();
        assert_eq!(st.held.as_deref(), Some("held: secret PANEL_TOKEN unset"));
        assert_eq!(st.ticks, 0);
        // Set, and the node has the key: runs.
        store.put_secret("b", "PANEL_TOKEN", &sealed, 1).unwrap();
        r.run_due(secs(t0, 60)).await;
        r.run_due(secs(t0, 90)).await;
        assert!(counter_value(&store, "b").is_some());
        assert!(r.status("b").unwrap().held.is_none());
        // A node whose keyring lacks that key holds it.
        let other = runner_with(&store, KEY_B);
        other.run_due(t0).await;
        other.run_due(secs(t0, 30)).await;
        let why = other.status("b").unwrap().held.unwrap();
        assert!(
            why.starts_with("held: key ") && why.ends_with(" missing"),
            "{why}"
        );
    }
    const ROUTE_TIMER: &str = r#"{"triggers":{"on_timer":true},"tick_interval_secs":30,"log":true,"routes":{"hosts":["*.mc.example.com"],"backends":["10.0.0.0/16"],"max_entries":4}}"#;

    const HOOKED: &str = r#"{"triggers":{"on_timer":true,"on_webhook":true},"tick_interval_secs":30,"log":true,"state":{"max_bytes":64}}"#;

    /// `on_webhook` bumps the byte under key `n` and answers 201 with an empty body.
    fn hooked() -> Vec<u8> {
        guest(
            HOOKED,
            r#"(data (i32.const 200) "{\"status\":201}")
               (func (export "init") (param i32 i32))
               (func (export "on_timer"))
               (func (export "on_webhook") (param i32 i32)
                 (drop (call $get (i32.const 16) (i32.const 1) (i32.const 100) (i32.const 1)))
                 (i32.store8 (i32.const 100)
                   (i32.add (i32.load8_u (i32.const 100)) (i32.const 1)))
                 (drop (call $put (i32.const 16) (i32.const 1) (i32.const 100) (i32.const 1)))
                 (drop (call $respond (i32.const 200) (i32.const 14))))"#,
        )
    }

    /// A valid install id for tests that go through `set_suspended` (which validates).
    const AID: &str = "000000000000000a";

    const HID: &str = "00000000000000aa";

    /// A webhook-enabled install (a valid id and sha, which `set_webhook` checks).
    fn hooked_install(store: &PluginStore) {
        let module = hooked();
        let sha = "a".repeat(64);
        store.put_blob(&sha, &module).unwrap();
        store
            .create(&InstallRecord {
                id: HID.into(),
                name: "demo".into(),
                sha256: sha,
                size: module.len(),
                approved: inspect(&module).unwrap().caps,
                config: serde_json::json!({}),
                enabled: true,
                created_at: 1,
                created_by: None,
                webhook: None,
                suspended: std::collections::BTreeSet::default(),
            })
            .unwrap();
        let done = store.set_webhook(HID, Some(&"0".repeat(64))).unwrap();
        assert!(matches!(done, crate::plugins::Applied::Done(_)), "{done:?}");
    }

    fn request() -> wayhouse_plugin_host::WebhookRequest {
        wayhouse_plugin_host::WebhookRequest {
            method: "POST".into(),
            suffix: String::new(),
            query: String::new(),
            headers: BTreeMap::new(),
            body: vec![],
            idempotency_key: "k".into(),
        }
    }

    const HOOK_ONLY: &str =
        r#"{"triggers":{"on_webhook":true},"log":true,"state":{"max_bytes":64}}"#;

    #[tokio::test]
    async fn a_webhook_only_plugin_stays_cached_across_scans() {
        let (r, store, _d) = fixture(1, 4);
        let module = guest(
            HOOK_ONLY,
            r#"(data (i32.const 200) "{\"status\":201}")
               (func (export "init") (param i32 i32))
               (func (export "on_webhook") (param i32 i32)
                 (drop (call $respond (i32.const 200) (i32.const 14))))"#,
        );
        let sha = "a".repeat(64);
        store.put_blob(&sha, &module).unwrap();
        store
            .create(&InstallRecord {
                id: HID.into(),
                name: "demo".into(),
                sha256: sha,
                size: module.len(),
                approved: inspect(&module).unwrap().caps,
                config: serde_json::json!({}),
                enabled: true,
                created_at: 1,
                created_by: None,
                webhook: None,
                suspended: std::collections::BTreeSet::default(),
            })
            .unwrap();
        store.set_webhook(HID, Some(&"0".repeat(64))).unwrap();
        r.run_hook(HID, Hook::Webhook(request())).await.unwrap();
        assert!(r.schedule.lock().await.loaded.contains_key(HID));
        r.run_due(Instant::now()).await;
        assert!(
            r.schedule.lock().await.loaded.contains_key(HID),
            "the scan evicted a plugin that only has a webhook"
        );
    }

    /// Keeps the fixture's only worker busy for `ms`.
    fn occupy(r: &Arc<Runner>, ms: u64) {
        let pool = r.pool.clone();
        std::thread::spawn(move || {
            let _ = pool.call(move || std::thread::sleep(Duration::from_millis(ms)));
        });
        std::thread::sleep(Duration::from_millis(50));
    }

    #[tokio::test]
    async fn a_hook_whose_caller_disconnects_still_commits_its_state() {
        let (r, store, _d) = fixture(1, 4);
        hooked_install(&store);
        r.run_hook(HID, Hook::Webhook(request())).await.unwrap();
        occupy(&r, 300);
        let caller = r.clone();
        let call =
            tokio::spawn(async move { caller.run_hook(HID, Hook::Webhook(request())).await });
        tokio::time::sleep(Duration::from_millis(100)).await;
        call.abort(); // what the server does when the sender goes away

        // The next call waits for the abandoned one and sees its state.
        r.run_hook(HID, Hook::Webhook(request())).await.unwrap();
        assert_eq!(counter_value(&store, HID), Some(3));
    }

    #[tokio::test]
    async fn a_changed_approval_withdraws_old_ports_and_the_next_tick_replaces_them() {
        let (r, store, _d) = fixture(1, 4);
        let caps = r#"{"triggers":{"on_timer":true},"tick_interval_secs":30,"port_routes":{"ports":["${opt:p}"],"proto":["udp"],"backends":["10.0.0.0/8"],"max_entries":4}}"#;
        let manifest = r#"{"name":"bound","options":{"type":"object","required":["p"],"properties":{"p":{"type":"string"}}},"bindings":[{"option":"p","kind":"port_range"}]}"#;
        let set = r#"[{"key":"a","backend":"10.0.0.1:1","proto":"udp"}]"#;
        let esc = |s: &str| s.replace('"', "\\\"");
        let module = wat::parse_str(format!(
            r#"(module
  (@custom "wayhouse.plugin-abi" "{ABI}")
  (@custom "wayhouse.plugin-caps" "{}")
  (@custom "wayhouse.plugin-manifest" "{}")
  (import "wayhouse" "port_routes_set" (func $prs (param i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 300) "{}")
  (func (export "alloc") (param i32) (result i32) (i32.const 1024))
  (func (export "init") (param i32 i32))
  (func (export "on_timer") (drop (call $prs (i32.const 300) (i32.const {})))))"#,
            esc(caps),
            esc(manifest),
            esc(set),
            set.len()
        ))
        .unwrap();
        let info = inspect(&module).unwrap();
        let old = serde_json::json!({"p": "30000-30009"});
        let new = serde_json::json!({"p": "31000-31009"});
        let (was, now) = (
            info.effective_caps(&old).unwrap(),
            info.effective_caps(&new).unwrap(),
        );
        install_approved(&store, AID, &module, was.clone());
        store.set_config(AID, &old, &was, &was).unwrap();
        let ports = || -> Vec<u16> {
            let overlay = store.overlay().unwrap();
            overlay.port_routes.iter().map(|p| p.port).collect()
        };
        let t0 = Instant::now();
        r.run_due(t0).await;
        r.run_due(secs(t0, 30)).await;
        assert_eq!(ports(), [30000], "{:?}", r.status(AID));

        // The operator moves the range; the plugin goes on declaring the same set.
        store.set_config(AID, &new, &was, &now).unwrap();
        assert!(ports().is_empty(), "a port that is no longer approved");
        r.run_due(secs(t0, 60)).await;
        r.run_due(secs(t0, 90)).await;
        assert_eq!(ports(), [31000], "{:?}", r.status(AID));
    }

    #[test]
    fn a_changed_approval_withdraws_hostnames_and_backends_it_no_longer_covers() {
        let (_r, store, _d) = fixture(1, 4);
        let caps = |host: &str, net: &str| {
            let json = format!(
                r#"{{"log":true,"routes":{{"hosts":["{host}"],"backends":["{net}"],"max_entries":4}}}}"#
            );
            wayhouse_plugin_host::Capabilities::parse(json.as_bytes()).unwrap()
        };
        let was = caps("*.a.example", "10.1.0.0/16");
        install_approved(&store, AID, &counter(), was.clone());
        let route = |host: &str, backend: &str| wayhouse_plugin_host::RouteEntry {
            host: host.into(),
            backend: backend.into(),
            kind: wayhouse_plugin_host::routes::RouteKind::default(),
        };
        let set = [
            route("x.a.example", "10.1.0.1:1"),
            route("y.a.example", "10.1.9.1:1"),
        ];
        store
            .commit_state_routes(AID, 0, &BTreeMap::new(), Some(&set))
            .unwrap();
        let hosts = || -> Vec<String> {
            let overlay = store.overlay().unwrap();
            overlay.routes.into_iter().map(|r| r.host).collect()
        };
        assert_eq!(hosts().len(), 2);
        let config = serde_json::json!({});
        let narrower = caps("*.a.example", "10.1.0.0/24");
        store.set_config(AID, &config, &was, &narrower).unwrap();
        assert_eq!(hosts(), ["x.a.example"]);
        let other = caps("*.b.example", "10.1.0.0/24");
        store.set_config(AID, &config, &narrower, &other).unwrap();
        assert!(hosts().is_empty());
    }

    #[tokio::test]
    async fn the_install_list_is_read_again_only_after_the_store_changed() {
        let (r, store, _d) = fixture(1, 4);
        install(&store, "a", &counter());
        let first = r.installs().await.unwrap();
        let again = r.installs().await.unwrap();
        assert!(
            Arc::ptr_eq(&first, &again),
            "an unchanged store is not listed twice"
        );
        let id = first[0].id.clone();
        store.set_enabled(&id, false).unwrap();
        let after = r.installs().await.unwrap();
        assert!(!Arc::ptr_eq(&first, &after));
        assert!(!after[0].enabled, "a change shows in the next list");
    }

    #[tokio::test]
    async fn a_slow_tick_does_not_hold_up_the_scan_or_the_other_installs() {
        let (r, store, _d) = fixture(1, 4);
        install(&store, "a", &counter());
        install(&store, "b", &counter());
        let t0 = Instant::now();
        r.run_due(t0).await; // schedules both for t0 + 30 s
                             // Install a's turn is taken, so its tick waits, as a slow tick would.
        let hold = r.install_lock("a").await;
        let mut running = tokio::task::JoinSet::new();
        tokio::time::timeout(Duration::from_secs(2), r.scan(secs(t0, 30), &mut running))
            .await
            .expect("the scan waited for a tick");
        for _ in 0..200 {
            if counter_value(&store, "b") == Some(1) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(counter_value(&store, "b"), Some(1), "b ticked on time");
        assert_eq!(counter_value(&store, "a"), None);
        // While a's tick is still in flight, the next scan starts no second one for it.
        r.scan(secs(t0, 61), &mut running).await;
        drop(hold);
        while running.join_next().await.is_some() {}
        assert_eq!(counter_value(&store, "a"), Some(1), "one call per install");
    }

    #[tokio::test]
    async fn a_tick_that_waited_for_its_turn_does_not_run_after_leadership_moved() {
        let (r, store, _d) = fixture(1, 4);
        install(&store, "a", &counter());
        let rec = store.list().unwrap().remove(0);
        // Standalone, the only valid term is `None`; a tick scheduled under term 5 is stale.
        r.clone().tick(rec.clone(), Instant::now(), Some(5)).await;
        assert_eq!(counter_value(&store, "a"), None);
        r.clone().tick(rec, Instant::now(), None).await;
        assert_eq!(counter_value(&store, "a"), Some(1));
    }

    #[tokio::test]
    async fn a_tick_that_waited_for_its_turn_uses_the_record_as_it_is_now() {
        let (r, store, _d) = fixture(1, 4);
        install(&store, "a", &counter());
        // The scan captured the record, then the operator disabled the install while the
        // tick waited behind a webhook.
        let rec = store.list().unwrap().remove(0);
        store.set_enabled("a", false).unwrap();
        r.clone().tick(rec, Instant::now(), None).await;
        // The guest must not even run (its HTTP effects would go out before the commit is
        // refused as stale), so no log line and no tick is recorded.
        assert!(
            r.status("a")
                .is_none_or(|s| s.ticks == 0 && s.logs.is_empty()),
            "a disabled install ran"
        );
    }

    #[tokio::test]
    async fn a_stored_huge_tick_interval_does_not_panic_the_scan() {
        let (r, store, _d) = fixture(1, 4);
        let module = counter();
        store.put_blob("sha-a", &module).unwrap();
        let mut approved = inspect(&module).unwrap().caps;
        approved.tick_interval_secs = u64::MAX;
        store
            .create(&InstallRecord {
                id: "a".into(),
                name: "demo".into(),
                sha256: "sha-a".into(),
                size: module.len(),
                approved,
                config: serde_json::json!({}),
                enabled: true,
                created_at: 1,
                created_by: None,
                webhook: None,
                suspended: std::collections::BTreeSet::default(),
            })
            .unwrap();
        let t0 = Instant::now();
        r.run_due(t0).await;
        r.run_due(secs(t0, 3600)).await;
    }

    #[tokio::test]
    async fn a_webhook_call_commits_its_state_before_it_answers() {
        let (r, store, _d) = fixture(1, 4);
        hooked_install(&store);
        let reply = r.run_hook(HID, Hook::Webhook(request())).await.unwrap();
        assert_eq!(reply.unwrap().status, 201);
        assert_eq!(counter_value(&store, HID), Some(1));
        // An install without a webhook (or a disabled one) is not found.
        store.set_webhook(HID, None).unwrap();
        assert!(matches!(
            r.run_hook(HID, Hook::Webhook(request())).await,
            Err(HookError::NotFound)
        ));
    }

    #[tokio::test]
    async fn a_suspended_capability_fails_the_next_call_and_resuming_needs_no_reload() {
        let (r, store, _d) = fixture(1, 4);
        hooked_install(&store);
        r.run_hook(HID, Hook::Webhook(request())).await.unwrap();
        assert_eq!(counter_value(&store, HID), Some(1));
        let state: std::collections::BTreeSet<String> = ["state".to_string()].into();
        store.set_suspended(HID, &state).unwrap();
        // The cached plugin is reused (suspending is not part of the load key) and refuses.
        assert!(r.run_hook(HID, Hook::Webhook(request())).await.is_err());
        assert_eq!(counter_value(&store, HID), Some(1), "nothing was written");
        store
            .set_suspended(HID, &std::collections::BTreeSet::default())
            .unwrap();
        r.run_hook(HID, Hook::Webhook(request())).await.unwrap();
        assert_eq!(counter_value(&store, HID), Some(2));
    }

    #[tokio::test]
    async fn hooks_beyond_the_queue_are_refused_and_counted() {
        let (r, store, _d) = fixture(1, 8);
        hooked_install(&store);
        // Hold the install's turn so the hooks pile up behind it.
        let turn = r.install_lock(HID).await;
        let waiting: Vec<_> = (0..HOOK_QUEUE)
            .map(|_| {
                let r = r.clone();
                tokio::spawn(async move { r.run_hook(HID, Hook::Webhook(request())).await })
            })
            .collect();
        // Let them all take a place in the queue.
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        assert!(matches!(
            r.run_hook(HID, Hook::Webhook(request())).await,
            Err(HookError::QueueFull)
        ));
        assert_eq!(r.status(HID).unwrap().hooks_dropped, 1);
        drop(turn);
        for w in waiting {
            assert!(w.await.unwrap().is_ok());
        }
        assert_eq!(
            counter_value(&store, HID),
            Some(u8::try_from(HOOK_QUEUE).unwrap())
        );
        // Places are free again afterwards.
        assert!(r.run_hook(HID, Hook::Webhook(request())).await.is_ok());
    }

    const HEALTHY: &str = r#"{"triggers":{"on_timer":true,"on_event":["backend_health"]},"tick_interval_secs":30,"log":true,"state":{"max_bytes":64},"backends":{"networks":["10.0.0.0/16"],"max_entries":8}}"#;

    #[tokio::test]
    async fn a_backend_going_down_reaches_only_plugins_whose_networks_hold_it() {
        let (r, store, _d) = fixture(1, 4);
        let module = guest(
            HEALTHY,
            r#"(func (export "init") (param i32 i32))
               (func (export "on_timer"))
               (func (export "on_event") (param i32 i32 i32 i32)
                 (drop (call $get (i32.const 16) (i32.const 1) (i32.const 100) (i32.const 1)))
                 (i32.store8 (i32.const 100)
                   (i32.add (i32.load8_u (i32.const 100)) (i32.const 1)))
                 (drop (call $put (i32.const 16) (i32.const 1) (i32.const 100) (i32.const 1))))"#,
        );
        let sha = "c".repeat(64);
        store.put_blob(&sha, &module).unwrap();
        store
            .create(&InstallRecord {
                id: HID.into(),
                name: "health".into(),
                sha256: sha,
                size: module.len(),
                approved: inspect(&module).unwrap().caps,
                config: serde_json::json!({}),
                enabled: true,
                created_at: 2,
                created_by: None,
                webhook: None,
                suspended: std::collections::BTreeSet::default(),
            })
            .unwrap();
        // Outside the plugin's networks: it hears nothing.
        r.report_health("p1", true, &[("192.168.0.9:25565".into(), false)], None)
            .unwrap();
        // Inside: one event.
        r.report_health("p1", false, &[("10.0.0.5:25565".into(), false)], None)
            .unwrap();
        for _ in 0..200 {
            if counter_value(&store, HID).is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(counter_value(&store, HID), Some(1));
        // The same word again is not news.
        r.report_health("p1", false, &[("10.0.0.5:25565".into(), false)], None)
            .unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(counter_value(&store, HID), Some(1));
    }

    #[test]
    fn a_leader_without_a_recent_quorum_ack_is_not_trusted() {
        assert!(quorum_fresh(Some(0)));
        assert!(quorum_fresh(Some(4_999)));
        assert!(!quorum_fresh(Some(5_000)));
        assert!(!quorum_fresh(None));
    }

    #[tokio::test]
    async fn fleet_nodes_carry_the_operators_tags_over_the_nodes_own() {
        use crate::ui_data::{Kind, UiOp, UiStore};
        let (r, _store, dir) = fixture(1, 4);
        let ui = UiStore::open(&crate::kv::Db::open(dir.path().join("ui")).unwrap()).unwrap();
        ui.apply_local(&UiOp::Put {
            kind: Kind::NodeTags,
            name: "fra-1".into(),
            value: serde_json::json!({"name": "fra-1", "tags": {"tier": "core", "rack": "r12"}}),
        })
        .unwrap();
        r.set_operator_tags(ui);
        let node = super::super::node_board::NodeReport {
            instance: "fra-1".into(),
            region: Some("eu".into()),
            tags: BTreeMap::from([("tier".into(), "edge".into()), ("own".into(), "x".into())]),
            public_addrs: vec!["203.0.113.10".parse().unwrap()],
            ready: true,
            draining: false,
        };
        r.report_health("p1", true, &[], Some(node)).unwrap();
        let seen = r.fleet_nodes();
        assert!(!seen.warm, "a runner that never led is cold");
        let tags = &seen.nodes[0].tags;
        assert_eq!(tags["tier"], "core");
        assert_eq!(tags["rack"], "r12");
        assert_eq!(tags["own"], "x");
        assert!(seen.nodes[0].up);
    }

    const EVENTED: &str = r#"{"triggers":{"on_timer":true,"on_event":["config_revision"]},"tick_interval_secs":30,"log":true,"state":{"max_bytes":64}}"#;

    #[tokio::test]
    async fn events_reach_only_installs_that_approved_the_kind() {
        let (r, store, _d) = fixture(1, 4);
        let module = guest(
            EVENTED,
            r#"(func (export "init") (param i32 i32))
               (func (export "on_timer"))
               (func (export "on_event") (param i32 i32 i32 i32)
                 (drop (call $get (i32.const 16) (i32.const 1) (i32.const 100) (i32.const 1)))
                 (i32.store8 (i32.const 100)
                   (i32.add (i32.load8_u (i32.const 100)) (i32.const 1)))
                 (drop (call $put (i32.const 16) (i32.const 1) (i32.const 100) (i32.const 1))))"#,
        );
        install(&store, "a", &counter());
        let sha = "b".repeat(64);
        store.put_blob(&sha, &module).unwrap();
        store
            .create(&InstallRecord {
                id: HID.into(),
                name: "evt".into(),
                sha256: sha,
                size: module.len(),
                approved: inspect(&module).unwrap().caps,
                config: serde_json::json!({}),
                enabled: true,
                created_at: 2,
                created_by: None,
                webhook: None,
                suspended: std::collections::BTreeSet::default(),
            })
            .unwrap();
        crate::plugins::events::deliver(
            &r,
            &store,
            "config_revision",
            &serde_json::json!({ "revision": 4 }),
        );
        crate::plugins::events::deliver(&r, &store, "plugin_changed", &serde_json::json!({}));
        for _ in 0..200 {
            if counter_value(&store, HID).is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            counter_value(&store, HID),
            Some(1),
            "once, for the kind it approved"
        );
        assert_eq!(
            counter_value(&store, "a"),
            None,
            "the timer-only install gets none"
        );
    }

    #[tokio::test]
    async fn a_plugin_that_declares_routes_has_them_committed_once() {
        let (r, store, _d) = fixture(1, 4);
        // Declares one route on every tick.
        let doc = r#"[{"host":"a.mc.example.com","backend":"10.0.1.2:25565"}]"#;
        let escaped = doc.replace('"', "\\\"");
        let m = guest(
            ROUTE_TIMER,
            &format!(
                r#"(data (i32.const 300) "{escaped}")
                   (func (export "init") (param i32 i32))
                   (func (export "on_timer")
                     (drop (call $rs (i32.const 300) (i32.const {}))))"#,
                doc.len()
            ),
        );
        install(&store, AID, &m);
        let t0 = Instant::now();
        r.run_due(t0).await;
        r.run_due(secs(t0, 30)).await;
        let routes = store.routes(AID).unwrap();
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].host, "a.mc.example.com");
        assert_eq!(store.overlay().unwrap().routes.len(), 1);
        // Suspending `routes` withdraws what the plugin already committed (not only its
        // next `routes_set`), keeps the stored table, and resuming brings it back.
        let off: std::collections::BTreeSet<String> = ["routes".to_string()].into();
        store.set_suspended(AID, &off).unwrap();
        assert!(store.overlay().unwrap().routes.is_empty());
        assert_eq!(store.routes(AID).unwrap().len(), 1);
        store
            .set_suspended(AID, &std::collections::BTreeSet::default())
            .unwrap();
        assert_eq!(store.overlay().unwrap().routes.len(), 1);
        // Disabling the install withdraws its routes from the overlay.
        store.set_enabled(AID, false).unwrap();
        assert!(store.overlay().unwrap().routes.is_empty());
    }
    #[tokio::test]
    async fn routes_go_stale_after_a_grace_and_are_withdrawn_at_twice_that() {
        let (r, store, _d) = fixture(1, 4);
        // Fails every tick, so the clock for its routes never restarts.
        let m = guest(
            ROUTE_TIMER,
            r#"(func (export "init") (param i32 i32))
               (func (export "on_timer") unreachable)"#,
        );
        install(&store, AID, &m);
        let seeded = [wayhouse_plugin_host::RouteEntry {
            host: "a.mc.example.com".into(),
            backend: "10.0.1.2:25565".into(),
            kind: wayhouse_plugin_host::routes::RouteKind::default(),
        }];
        store
            .commit_state_routes(AID, 0, &BTreeMap::new(), Some(&seeded))
            .unwrap();
        let t0 = Instant::now();
        r.run_due(t0).await;
        // 30 s interval: grace is the 10 minute floor.
        r.run_due(secs(t0, 599)).await;
        assert!(!r.status(AID).unwrap().routes_stale);
        r.run_due(secs(t0, 600)).await;
        assert!(r.status(AID).unwrap().routes_stale);
        assert_eq!(store.overlay().unwrap().routes.len(), 1, "still published");
        r.run_due(secs(t0, 1199)).await;
        assert_eq!(store.overlay().unwrap().routes.len(), 1);
        r.run_due(secs(t0, 1200)).await;
        assert!(store.overlay().unwrap().routes.is_empty(), "withdrawn");
        assert!(store.routes(AID).unwrap().is_empty());
    }

    const PORT_TIMER: &str = r#"{"triggers":{"on_timer":true},"tick_interval_secs":30,"log":true,"state":{"max_bytes":256},"port_routes":{"ports":["30000-30009"],"proto":["udp","tcp"],"backends":["10.0.0.0/16"],"max_entries":4}}"#;

    /// Declares `doc` on every tick, then stores whatever `port_routes_get` reports under `n`.
    fn port_guest(doc: &str) -> Vec<u8> {
        let escaped = doc.replace('"', "\\\"");
        guest(
            PORT_TIMER,
            &format!(
                r#"(data (i32.const 300) "{escaped}")
                   (func (export "init") (param i32 i32))
                   (func (export "on_timer") (local $n i32)
                     (drop (call $prs (i32.const 300) (i32.const {})))
                     (local.set $n (call $prg (i32.const 8192) (i32.const 1024)))
                     (if (i32.gt_s (local.get $n) (i32.const 0))
                       (then (drop (call $put (i32.const 16) (i32.const 1)
                                      (i32.const 8192) (local.get $n))))))"#,
                doc.len()
            ),
        )
    }

    #[tokio::test]
    async fn a_plugin_that_declares_port_routes_gets_stable_entry_ports() {
        let (r, store, _d) = fixture(1, 4);
        let doc = r#"[{"key":"srv-a","backend":"10.0.1.2:7777","proto":"udp","prefer":30005},{"key":"srv-b","backend":"10.0.1.3:25565","proto":"both"}]"#;
        install(&store, AID, &port_guest(doc));
        let t0 = Instant::now();
        r.run_due(t0).await;
        r.run_due(secs(t0, 30)).await;
        let table = store.port_routes(AID).unwrap();
        let got: Vec<_> = table.iter().map(|a| (a.key.as_str(), a.port)).collect();
        assert_eq!(got, vec![("srv-a", Some(30005)), ("srv-b", Some(30000))]);
        // The plugin reads its assignments back on the next call.
        r.run_due(secs(t0, 60)).await;
        let (_, state) = store.state(AID).unwrap();
        assert_eq!(
            String::from_utf8(state["n"].clone()).unwrap(),
            r#"{"srv-a":30005,"srv-b":30000}"#
        );
        // The overlay carries the ports, and an unchanged declaration commits nothing more.
        let overlay = store.overlay().unwrap();
        let ports: Vec<_> = overlay
            .port_routes
            .iter()
            .map(|p| (p.port, p.backend.as_str(), p.owner.as_str()))
            .collect();
        assert_eq!(
            ports,
            vec![
                (30000, "10.0.1.3:25565", "plugin:000000000000000a"),
                (30005, "10.0.1.2:7777", "plugin:000000000000000a")
            ]
        );
        assert!(overlay.exhausted.is_empty());
        // Suspending `port_routes` withdraws the listeners and keeps the ports reserved;
        // resuming brings the same ports back.
        let off: std::collections::BTreeSet<String> = ["port_routes".to_string()].into();
        store.set_suspended(AID, &off).unwrap();
        assert!(store.overlay().unwrap().port_routes.is_empty());
        assert_eq!(store.port_ledger().unwrap().owners.len(), 2);
        store
            .set_suspended(AID, &std::collections::BTreeSet::default())
            .unwrap();
        assert_eq!(store.overlay().unwrap().port_routes.len(), 2);
        // Disabling the install withdraws the routes but keeps the ports reserved.
        store.set_enabled(AID, false).unwrap();
        assert!(store.overlay().unwrap().port_routes.is_empty());
        assert_eq!(store.port_ledger().unwrap().owners.len(), 2);
        // Deleting releases them into quarantine.
        store.delete(AID).unwrap();
        let ledger = store.port_ledger().unwrap();
        assert!(ledger.owners.is_empty());
        assert_eq!(ledger.quarantine.len(), 2);
    }

    #[test]
    fn a_cached_plugin_is_reused_only_for_the_same_module_caps_and_config() {
        let rec = |approved: &str, config: serde_json::Value| InstallRecord {
            id: "00000000000000aa".into(),
            name: "demo".into(),
            sha256: "a".repeat(64),
            size: 3,
            approved: wayhouse_plugin_host::Capabilities::parse(approved.as_bytes()).unwrap(),
            config,
            enabled: true,
            created_at: 1,
            created_by: None,
            webhook: None,
            suspended: std::collections::BTreeSet::default(),
        };
        let base = LoadKey::of(&rec(r#"{"log":true}"#, serde_json::json!({})));
        assert!(base == LoadKey::of(&rec(r#"{"log":true}"#, serde_json::json!({}))));
        assert!(
            base != LoadKey::of(&rec(r#"{}"#, serde_json::json!({}))),
            "caps revoked"
        );
        assert!(base != LoadKey::of(&rec(r#"{"log":true}"#, serde_json::json!({"a": 1}))));
    }

    /// Logs "hello" at each tick; its `log` capability is fixed, its routes are bound.
    fn bound_counter() -> Vec<u8> {
        let caps = r#"{"triggers":{"on_timer":true},"tick_interval_secs":30,"log":true,"routes":{"hosts":["${opt:pat}"],"backends":["10.0.0.0/16"],"max_entries":4}}"#;
        let manifest = r#"{"name":"bound","options":{"type":"object","required":["pat"],"properties":{"pat":{"type":"string"}}},"bindings":[{"option":"pat","kind":"route_host_pattern"}]}"#;
        let esc = |s: &str| s.replace('"', "\\\"");
        wat::parse_str(format!(
            r#"(module
  (@custom "wayhouse.plugin-abi" "{ABI}")
  (@custom "wayhouse.plugin-caps" "{}")
  (@custom "wayhouse.plugin-manifest" "{}")
  (import "wayhouse" "log" (func $log (param i32 i32 i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "hello")
  (func (export "alloc") (param i32) (result i32) (i32.const 1024))
  (func (export "init") (param i32 i32))
  (func (export "on_timer") (call $log (i32.const 2) (i32.const 0) (i32.const 5))))"#,
            esc(caps),
            esc(manifest)
        ))
        .unwrap()
    }

    fn bound_install(store: &PluginStore, id: &str, module: &[u8], approved_pat: &str, pat: &str) {
        let sha = format!("{id:0>64}");
        store.put_blob(&sha, module).unwrap();
        store
            .create(&InstallRecord {
                id: id.into(),
                name: "demo".into(),
                sha256: sha,
                size: module.len(),
                approved: inspect(module)
                    .unwrap()
                    .effective_caps(&serde_json::json!({"pat": approved_pat}))
                    .unwrap(),
                config: serde_json::json!({"pat": pat}),
                enabled: true,
                created_at: 1,
                created_by: None,
                webhook: None,
                suspended: std::collections::BTreeSet::default(),
            })
            .unwrap();
    }

    #[tokio::test]
    async fn a_bound_install_runs_with_its_config_inside_the_approval() {
        let (r, store, _d) = fixture(1, 4);
        bound_install(
            &store,
            "a",
            &bound_counter(),
            "*.mc.example.com",
            "*.mc.example.com",
        );
        let t0 = Instant::now();
        r.run_due(t0).await;
        r.run_due(secs(t0, 30)).await;
        let st = r.status("a").unwrap();
        assert_eq!((st.last_ok, st.ticks), (Some(true), 1), "{st:?}");
    }

    #[tokio::test]
    async fn a_stored_config_wider_than_the_approval_does_not_run() {
        let (r, store, _d) = fixture(1, 4);
        bound_install(
            &store,
            "a",
            &bound_counter(),
            "a.mc.example.com",
            "*.mc.example.com",
        );
        let t0 = Instant::now();
        r.run_due(t0).await;
        r.run_due(secs(t0, 30)).await;
        let st = r.status("a").unwrap();
        assert_eq!(st.last_ok, Some(false), "{st:?}");
        assert!(
            st.last_error
                .as_deref()
                .is_some_and(|e| e.contains("not approved")),
            "{st:?}"
        );
    }

    #[tokio::test]
    async fn a_config_edit_is_picked_up_on_the_next_tick() {
        let (r, store, _d) = fixture(1, 4);
        bound_install(
            &store,
            "00000000000000aa",
            &bound_counter(),
            "a.mc.example.com",
            "*.mc.example.com",
        );
        let t0 = Instant::now();
        r.run_due(t0).await;
        r.run_due(secs(t0, 30)).await;
        assert_eq!(r.status("00000000000000aa").unwrap().last_ok, Some(false));
        let approved = store.get("00000000000000aa").unwrap().unwrap().approved;
        let applied = store
            .set_config(
                "00000000000000aa",
                &serde_json::json!({"pat": "a.mc.example.com"}),
                &approved,
                &approved,
            )
            .unwrap();
        assert_eq!(applied, crate::plugins::Applied::Done(None));
        r.run_due(secs(t0, 600)).await;
        r.run_due(secs(t0, 700)).await;
        let st = r.status("00000000000000aa").unwrap();
        assert_eq!(st.last_ok, Some(true), "{st:?}");
    }
}
