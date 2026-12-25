//! Compiling plugins and running their entry points under limits.
//!
//! Every call gets a fresh `Store` and `Instance`; nothing survives in guest memory
//! between calls. A call's effects (state writes, log lines) are returned as a value and
//! never applied here: the caller commits them as one entry, which is what lets the
//! controller tag the entry with the leader term and reject it when stale.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use anyhow::Context;
use wasmtime::{
    AsContextMut, Caller, Config, Engine, Extern, ExternType, FuncType, Instance, Linker, Memory,
    Module, Store, StoreLimits, StoreLimitsBuilder, Trap, ValType,
};

use crate::caps::Capabilities;
use crate::http::{HttpCall, HttpEngine, MAX_REQUEST_BODY};
use crate::module::{inspect, ModuleError, ModuleInfo};

/// Epoch ticks a call may span before it traps. The ticker runs at
/// `call_timeout / EPOCH_DEADLINE_TICKS`, so a call gets between `call_timeout / 2` and
/// `call_timeout` (the same scheme as the sniffer loader).
const EPOCH_DEADLINE_TICKS: u64 = 2;
/// Longest state key the host accepts.
pub const MAX_KEY_BYTES: usize = 256;
/// Most keys a plugin's state may hold. The byte cap alone lets tiny keys pile up, which
/// inflates the per-call clone of the state and every snapshot.
pub const MAX_STATE_ENTRIES: usize = 1024;
/// Largest `routes_set` document accepted (the entry cap bounds it further).
const MAX_ROUTES_DOC: usize = 64 * 1024;

/// Longest log line kept; longer ones are truncated.
pub const MAX_LOG_LINE_BYTES: usize = 1024;

/// A plugin's persisted state as the call starts.
pub type StateSnapshot = BTreeMap<String, Vec<u8>>;

/// Per-call limits.
#[derive(Debug, Clone)]
pub struct Limits {
    pub call_timeout: Duration,
    pub max_memory_bytes: usize,
    /// Elements a guest table may hold, at instantiation and when it grows.
    pub max_table_elements: usize,
    /// Structural limits checked before compiling.
    pub bounds: crate::bounds::Bounds,
    /// Log lines kept per call; further lines are counted in [`Effects::logs_dropped`].
    pub max_log_lines: usize,
    /// `state_put` calls accepted per call; further puts return `-1`.
    pub max_state_ops: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            call_timeout: Duration::from_secs(5),
            max_memory_bytes: 64 * 1024 * 1024,
            max_table_elements: 10_000,
            bounds: crate::bounds::Bounds::default(),
            max_log_lines: 64,
            max_state_ops: 256,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Error,
    Warn,
    Info,
    Debug,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogLine {
    pub level: LogLevel,
    pub msg: String,
}

/// What one call did, for the caller to commit.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Effects {
    pub state_puts: BTreeMap<String, Vec<u8>>,
    pub logs: Vec<LogLine>,
    pub logs_dropped: usize,
    /// The call used the `log` import.
    pub used_log: bool,
    /// The call used `state_get` or `state_put`.
    pub used_state: bool,
    /// The call used `http_request`.
    pub used_http: bool,
    /// The route set the call declared with `routes_set` (the last call wins), or `None`
    /// when it did not declare one. `Some(vec![])` means "no routes".
    pub routes: Option<Vec<crate::routes::RouteEntry>>,
    /// The port route set the call declared with `port_routes_set` (the last call wins),
    /// or `None` when it did not declare one. `Some(vec![])` means "no port routes".
    pub port_routes: Option<Vec<crate::port_routes::PortRouteEntry>>,
    /// What the guest answered a webhook with (`webhook_respond`); `None` if it did not.
    pub webhook: Option<crate::webhook::WebhookResponse>,
    /// What the guest answered an `on_acme_dns` call with (`acme_dns_result`, the last call
    /// wins); `None` if it did not answer.
    pub acme_dns: Option<crate::acme_dns::AcmeDnsAnswer>,
}

#[derive(Debug, thiserror::Error)]
pub enum CallError {
    /// The payload is the log lines written before the limit hit (empty when none).
    #[error("the call ran past its time limit{0}")]
    Timeout(String),
    #[error("the call used the `{0}` capability, which was not approved")]
    CapabilityDenied(&'static str),
    #[error("the call trapped: {0}")]
    Trap(String),
}

const MAX_PARTIAL_LOG_BYTES: usize = 2048;

/// The lines a failed call logged, for its error text (state puts stay discarded).
fn partial_logs(logs: &[LogLine], scrubber: &crate::secret::Scrubber) -> String {
    if logs.is_empty() {
        return String::new();
    }
    let lines: Vec<String> = logs
        .iter()
        .map(|l| format!("{:?}: {}", l.level, scrubber.scrub_str(&l.msg)))
        .collect();
    let mut text = lines.join(" | ");
    // The error text ends up in the status; keep it short.
    if text.len() > MAX_PARTIAL_LOG_BYTES {
        let mut cut = MAX_PARTIAL_LOG_BYTES;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
        text.push('…');
    }
    format!(" (log before it failed: {text})")
}

struct CallState {
    limits: StoreLimits,
    caps: crate::caps::Capabilities,
    run: Limits,
    snapshot: Arc<StateSnapshot>,
    puts: BTreeMap<String, Vec<u8>>,
    /// Sum of key and value bytes of the merged (snapshot plus puts) state.
    state_bytes: usize,
    /// Keys in the merged (snapshot plus puts) state.
    state_entries: usize,
    state_ops: usize,
    logs: Vec<LogLine>,
    logs_dropped: usize,
    used_log: bool,
    used_state: bool,
    used_http: bool,
    routes: Option<Vec<crate::routes::RouteEntry>>,
    port_routes: Option<Vec<crate::port_routes::PortRouteEntry>>,
    /// The entry ports the host assigned this plugin, as `port_routes_get` reports them.
    port_assignments: Arc<BTreeMap<String, u16>>,
    port_doc: Vec<u8>,
    /// The backend health the host holds, as `backends_get` reports it (filtered then).
    backend_status: Arc<Vec<crate::backends::BackendStatus>>,
    /// Built once per call: a guest looping on `backends_get` must not make the host
    /// rebuild (and copy) the document outside the fuel meter.
    backends_doc: Option<Arc<Vec<u8>>>,
    /// The edge-node board the host holds, as `fleet_nodes_get` reports it (filtered then).
    fleet_nodes: Arc<crate::fleet_nodes::FleetNodes>,
    /// Built once per call, like `backends_doc`.
    fleet_doc: Option<Arc<Vec<u8>>>,
    webhook: Option<crate::webhook::WebhookResponse>,
    acme_dns: Option<crate::acme_dns::AcmeDnsAnswer>,
    denied: Option<&'static str>,
    http: Option<Arc<HttpEngine>>,
    http_call: HttpCall,
    /// The response document of the last `http_request`, for `http_read` to copy out.
    http_doc: Vec<u8>,
}

impl CallState {
    fn current(&self, key: &str) -> Option<&Vec<u8>> {
        self.puts.get(key).or_else(|| self.snapshot.get(key))
    }
}

/// The shared engine and its epoch ticker.
pub struct PluginHost {
    engine: Engine,
    limits: Limits,
    /// The ticker thread runs while any clone of this handle (host or plugin) lives.
    alive: Arc<()>,
}

impl PluginHost {
    /// Build the engine and spawn its epoch-ticker thread.
    pub fn new(limits: Limits) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !limits.call_timeout.is_zero(),
            "the plugin call timeout must not be zero"
        );
        let mut cfg = Config::new();
        cfg.epoch_interruption(true);
        let engine =
            Engine::new(&cfg).map_err(|e| anyhow::anyhow!("building the plugin engine: {e}"))?;
        let tick = limits.call_timeout / u32::try_from(EPOCH_DEADLINE_TICKS).unwrap_or(2);
        let alive = Arc::new(());
        let watch: Weak<()> = Arc::downgrade(&alive);
        let ticker = engine.clone();
        std::thread::Builder::new()
            .name("wayhouse-plugin-epoch".into())
            .spawn(move || {
                while watch.upgrade().is_some() {
                    std::thread::sleep(tick);
                    ticker.increment_epoch();
                }
            })
            .context("spawning the plugin epoch-ticker thread")?;
        Ok(Self {
            engine,
            limits,
            alive,
        })
    }

    /// Validate and compile `bytes`: size, ABI, capabilities, imports, exports, and a
    /// trial instantiation under the call limits. No plugin entry point is called.
    ///
    /// `approved` is what the operator approved for this module's sha256. The module's
    /// own declaration must be within it, otherwise loading fails: a module cannot grant
    /// itself capabilities. The plugin then runs with its declaration, which is never
    /// wider than `approved`.
    pub fn load(&self, bytes: &[u8], approved: &Capabilities) -> Result<Plugin, ModuleError> {
        self.load_with_config(bytes, approved, &serde_json::Value::Null)
    }

    /// As [`load`](Self::load) for an install with `config`: a module with a manifest has
    /// its options checked and its capability placeholders filled in from `config`. The
    /// resulting effective set must be within `approved`, every time the module is loaded,
    /// so editing a stored option can never grant more than the operator approved. A bound
    /// module loaded without its options fails here.
    pub fn load_with_config(
        &self,
        bytes: &[u8],
        approved: &Capabilities,
        config: &serde_json::Value,
    ) -> Result<Plugin, ModuleError> {
        let mut info = inspect(bytes)?;
        info.caps = info.effective_caps(config)?;
        info.caps.check_within(approved)?;
        // The scan must not admit a table the runtime cap would then refuse at instantiation.
        let mut bounds = self.limits.bounds.clone();
        bounds.max_table_elements = bounds
            .max_table_elements
            .min(self.limits.max_table_elements as u64);
        crate::bounds::check(bytes, &bounds)?;
        let module =
            Module::new(&self.engine, bytes).map_err(|e| ModuleError::Compile(e.to_string()))?;
        for i in module.imports() {
            let known = i.module() == "wayhouse"
                && matches!(
                    i.name(),
                    "log"
                        | "state_get"
                        | "state_put"
                        | "http_request"
                        | "http_read"
                        | "routes_set"
                        | "port_routes_set"
                        | "port_routes_get"
                        | "backends_get"
                        | "fleet_nodes_get"
                        | "webhook_respond"
                        | "acme_dns_result"
                );
            if !known {
                return Err(ModuleError::UnexpectedImport(format!(
                    "{}::{}",
                    i.module(),
                    i.name()
                )));
            }
        }
        match module.get_export("memory") {
            Some(ExternType::Memory(_)) => {}
            Some(_) => return Err(ModuleError::WrongSignature("memory")),
            None => return Err(ModuleError::MissingExport("memory")),
        }
        let want = |name: &'static str, params: &[ValType], results: &[ValType]| match module
            .get_export(name)
        {
            Some(ExternType::Func(ft)) => {
                let expected = FuncType::new(
                    &self.engine,
                    params.iter().cloned(),
                    results.iter().cloned(),
                );
                if FuncType::eq(&ft, &expected) {
                    Ok(())
                } else {
                    Err(ModuleError::WrongSignature(name))
                }
            }
            Some(_) => Err(ModuleError::WrongSignature(name)),
            None => Err(ModuleError::MissingExport(name)),
        };
        want("alloc", &[ValType::I32], &[ValType::I32])?;
        want("init", &[ValType::I32, ValType::I32], &[])?;
        if info.caps.triggers.on_timer {
            want("on_timer", &[], &[])?;
        }
        if info.caps.triggers.on_webhook {
            want("on_webhook", &[ValType::I32, ValType::I32], &[])?;
        }
        if info.caps.triggers.on_acme_dns {
            want("on_acme_dns", &[ValType::I32, ValType::I32], &[])?;
        }
        if !info.caps.triggers.on_event.is_empty() {
            want(
                "on_event",
                &[ValType::I32, ValType::I32, ValType::I32, ValType::I32],
                &[],
            )?;
        }
        let plugin = Plugin {
            engine: self.engine.clone(),
            module,
            linker: linker(&self.engine),
            info,
            limits: self.limits.clone(),
            config: if config.is_null() {
                Vec::new()
            } else {
                serde_json::to_vec(config)
                    .map_err(|e| ModuleError::OptionsInvalid(e.to_string()))?
            },
            http: None,
            port_assignments: Mutex::default(),
            backend_status: Mutex::default(),
            fleet_nodes: Mutex::default(),
            suspended: Mutex::default(),
            _alive: self.alive.clone(),
        };
        let mut store = plugin.store(Arc::default());
        plugin
            .linker
            .instantiate(&mut store, &plugin.module)
            .map_err(|e| ModuleError::Instantiate(e.to_string()))?;
        Ok(plugin)
    }
}

/// A loaded plugin, ready to be instantiated per call.
pub struct Plugin {
    engine: Engine,
    module: Module,
    linker: Linker<CallState>,
    info: ModuleInfo,
    limits: Limits,
    /// What `init` is given in every instance: the install config this module was loaded with.
    config: Vec<u8>,
    http: Option<Arc<HttpEngine>>,
    /// What `port_routes_get` reports; the controller sets it before each call.
    port_assignments: Mutex<Arc<BTreeMap<String, u16>>>,
    /// What `backends_get` filters; the controller sets it before each call.
    backend_status: Mutex<Arc<Vec<crate::backends::BackendStatus>>>,
    /// What `fleet_nodes_get` filters; the controller sets it before each call.
    fleet_nodes: Mutex<Arc<crate::fleet_nodes::FleetNodes>>,
    /// Capabilities the operator switched off ([`Capabilities::suspend`]); the controller
    /// sets it before each call. Not part of what was approved, so resuming needs no approval.
    suspended: Mutex<Vec<String>>,
    _alive: Arc<()>,
}

impl Plugin {
    /// Sets the entry ports (`key -> port`) the next calls read back with `port_routes_get`.
    pub fn set_port_assignments(&self, assigned: Arc<BTreeMap<String, u16>>) {
        *self
            .port_assignments
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = assigned;
    }

    /// Sets the capabilities (names from [`crate::SUSPENDABLE`]) the next calls run without.
    pub fn set_suspended(&self, names: impl IntoIterator<Item = String>) {
        *self
            .suspended
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = names.into_iter().collect();
    }

    /// Sets the backend health the next calls read with `backends_get` (each plugin still
    /// sees only the backends inside its approved networks).
    pub fn set_backend_status(&self, status: Arc<Vec<crate::backends::BackendStatus>>) {
        *self
            .backend_status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = status;
    }

    /// Sets the edge-node board the next calls read with `fleet_nodes_get` (each plugin
    /// still sees only the nodes inside its approved networks).
    pub fn set_fleet_nodes(&self, nodes: Arc<crate::fleet_nodes::FleetNodes>) {
        *self
            .fleet_nodes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = nodes;
    }

    fn fleet_nodes(&self) -> Arc<crate::fleet_nodes::FleetNodes> {
        self.fleet_nodes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn backend_status(&self) -> Arc<Vec<crate::backends::BackendStatus>> {
        self.backend_status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn port_assignments(&self) -> Arc<BTreeMap<String, u16>> {
        self.port_assignments
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn info(&self) -> &ModuleInfo {
        &self.info
    }

    /// Gives the plugin its network: the engine that enforces its approved `http` hosts and
    /// secret bindings. Without one, `http_request` answers that no network is available.
    #[must_use]
    pub fn with_http(mut self, engine: Arc<HttpEngine>) -> Self {
        self.http = Some(engine);
        self
    }

    /// Call `init(config)` and report what it did. Every other call runs `init` again in its
    /// own instance, with the config of [`PluginHost::load_with_config`].
    pub fn init(&self, config: &[u8], state: &StateSnapshot) -> Result<Effects, CallError> {
        self.run(state, |store, inst| call_init(store, inst, config))
    }

    /// Call `on_timer()`. A plugin that did not declare the trigger is never called.
    pub fn on_timer(&self, state: &StateSnapshot) -> Result<Effects, CallError> {
        if !self.info.caps.triggers.on_timer {
            return Err(CallError::CapabilityDenied("on_timer"));
        }
        self.call(state, |store, inst| {
            inst.get_typed_func::<(), ()>(&mut *store, "on_timer")?
                .call(&mut *store, ())
        })
    }

    /// Call `on_webhook(request)`; the answer is [`Effects::webhook`]. A plugin that did
    /// not declare the trigger is never called.
    pub fn on_webhook(
        &self,
        state: &StateSnapshot,
        request: &crate::webhook::WebhookRequest,
    ) -> Result<Effects, CallError> {
        if !self.info.caps.triggers.on_webhook {
            return Err(CallError::CapabilityDenied("on_webhook"));
        }
        let doc = serde_json::to_vec(request).map_err(|e| CallError::Trap(e.to_string()))?;
        self.call(state, |store, inst| {
            let args = write_args(store, inst, &[&doc])?;
            inst.get_typed_func::<(i32, i32), ()>(&mut *store, "on_webhook")?
                .call(&mut *store, (args[0].0, args[0].1))
        })
    }

    /// Call `on_acme_dns(request)`; the answer is [`Effects::acme_dns`]. A plugin that did
    /// not declare the trigger is never called.
    pub fn on_acme_dns(
        &self,
        state: &StateSnapshot,
        request: &crate::acme_dns::AcmeDnsRequest,
    ) -> Result<Effects, CallError> {
        if !self.info.caps.triggers.on_acme_dns {
            return Err(CallError::CapabilityDenied("on_acme_dns"));
        }
        let doc = serde_json::to_vec(request).map_err(|e| CallError::Trap(e.to_string()))?;
        self.call(state, |store, inst| {
            let args = write_args(store, inst, &[&doc])?;
            inst.get_typed_func::<(i32, i32), ()>(&mut *store, "on_acme_dns")?
                .call(&mut *store, (args[0].0, args[0].1))
        })
    }

    /// Call `on_event(kind, payload)` for an event the plugin declared.
    pub fn on_event(
        &self,
        state: &StateSnapshot,
        kind: &str,
        payload: &[u8],
    ) -> Result<Effects, CallError> {
        if !self.info.caps.triggers.on_event.iter().any(|k| k == kind) {
            return Err(CallError::CapabilityDenied("on_event"));
        }
        // A suspended capability also silences the event that rides on it.
        if kind == "backend_health"
            && self
                .suspended
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .any(|n| n == "backends")
        {
            return Ok(Effects::default());
        }
        self.call(state, |store, inst| {
            let args = write_args(store, inst, &[kind.as_bytes(), payload])?;
            inst.get_typed_func::<(i32, i32, i32, i32), ()>(&mut *store, "on_event")?
                .call(&mut *store, (args[0].0, args[0].1, args[1].0, args[1].1))
        })
    }

    fn store(&self, snapshot: Arc<StateSnapshot>) -> Store<CallState> {
        let mut store = Store::new(&self.engine, self.call_state(snapshot));
        store.limiter(|s| &mut s.limits);
        store.set_epoch_deadline(EPOCH_DEADLINE_TICKS);
        store
    }

    /// What a call starts with: nothing used yet.
    fn call_state(&self, snapshot: Arc<StateSnapshot>) -> CallState {
        let state_entries = snapshot.len();
        let state_bytes = snapshot.iter().map(|(k, v)| k.len() + v.len()).sum();
        let mut caps = self.info.caps.clone();
        caps.suspend(
            self.suspended
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .map(String::as_str),
        );
        CallState {
            limits: StoreLimitsBuilder::new()
                .memory_size(self.limits.max_memory_bytes)
                .instances(1)
                .memories(1)
                .table_elements(self.limits.max_table_elements)
                .tables(4)
                .trap_on_grow_failure(true)
                .build(),
            caps,
            run: self.limits.clone(),
            snapshot,
            puts: BTreeMap::new(),
            state_bytes,
            state_entries,
            state_ops: 0,
            logs: Vec::new(),
            logs_dropped: 0,
            used_log: false,
            used_state: false,
            used_http: false,
            routes: None,
            port_routes: None,
            port_assignments: self.port_assignments(),
            port_doc: Vec::new(),
            backend_status: self.backend_status(),
            backends_doc: None,
            fleet_nodes: self.fleet_nodes(),
            fleet_doc: None,
            webhook: None,
            acme_dns: None,
            denied: None,
            http: self.http.clone(),
            http_call: HttpCall::default(),
            http_doc: Vec::new(),
        }
    }

    /// A call of an entry point: a fresh instance has nothing in memory, so it is set up with
    /// `init` first. What `init` does here (log lines, state writes, route sets, its HTTP
    /// calls) is dropped, as it was already reported by [`Plugin::init`] at load; only the
    /// time it takes counts, against the same deadline as the entry point.
    fn call(
        &self,
        state: &StateSnapshot,
        f: impl FnOnce(&mut Store<CallState>, &Instance) -> wasmtime::Result<()>,
    ) -> Result<Effects, CallError> {
        self.run(state, |store, inst| {
            call_init(store, inst, &self.config)?;
            let fresh = self.call_state(Arc::new(state.clone()));
            let replayed = std::mem::replace(store.data_mut(), fresh);
            // A secret `init` sent is still scrubbed from what the entry point logs.
            store.data_mut().http_call.scrubber = replayed.http_call.scrubber;
            f(store, inst)
        })
    }

    fn run(
        &self,
        state: &StateSnapshot,
        f: impl FnOnce(&mut Store<CallState>, &Instance) -> wasmtime::Result<()>,
    ) -> Result<Effects, CallError> {
        let mut store = self.store(Arc::new(state.clone()));
        let result = self
            .linker
            .instantiate(&mut store, &self.module)
            .and_then(|inst| f(&mut store, &inst));
        let st = store.into_data();
        if let Err(e) = result {
            if let Some(cap) = st.denied {
                return Err(CallError::CapabilityDenied(cap));
            }
            // The plugin's own lines are what the operator needs when a call fails.
            let partial = partial_logs(&st.logs, &st.http_call.scrubber);
            if e.downcast_ref::<Trap>() == Some(&Trap::Interrupt) {
                return Err(CallError::Timeout(partial));
            }
            return Err(CallError::Trap(format!("{e:#}{partial}")));
        }
        // Log lines get the same scrub as responses: whatever secret the call expanded.
        let mut logs = st.logs;
        if !st.http_call.scrubber.is_empty() {
            for line in &mut logs {
                line.msg = st.http_call.scrubber.scrub_str(&line.msg);
            }
        }
        let mut acme_dns = st.acme_dns;
        if let Some(answer) = &mut acme_dns {
            answer.message = st.http_call.scrubber.scrub_str(&answer.message);
        }
        Ok(Effects {
            state_puts: st.puts,
            logs,
            logs_dropped: st.logs_dropped,
            used_log: st.used_log,
            used_state: st.used_state,
            used_http: st.used_http,
            routes: st.routes,
            port_routes: st.port_routes,
            webhook: st.webhook,
            acme_dns,
        })
    }
}

/// Copies `config` into the guest and calls its `init` export.
fn call_init(store: &mut Store<CallState>, inst: &Instance, config: &[u8]) -> wasmtime::Result<()> {
    let (ptr, len) = if config.is_empty() {
        (0, 0)
    } else {
        write_args(store, inst, &[config])?[0]
    };
    inst.get_typed_func::<(i32, i32), ()>(&mut *store, "init")?
        .call(&mut *store, (ptr, len))
}

/// Copies each of `args` into guest memory through its `alloc` export; returns `(ptr, len)`.
fn write_args(
    store: &mut Store<CallState>,
    inst: &Instance,
    args: &[&[u8]],
) -> wasmtime::Result<Vec<(i32, i32)>> {
    let memory = guest_memory(store, inst)?;
    let alloc = inst.get_typed_func::<i32, i32>(&mut *store, "alloc")?;
    let mut out = Vec::with_capacity(args.len());
    for a in args {
        let len = i32::try_from(a.len())?;
        let ptr = alloc.call(&mut *store, len)?;
        if ptr == 0 {
            wasmtime::bail!("alloc returned 0 for a {len} byte argument");
        }
        memory.write(&mut *store, ptr as u32 as usize, a)?;
        out.push((ptr, len));
    }
    Ok(out)
}

fn guest_memory(store: &mut Store<CallState>, inst: &Instance) -> wasmtime::Result<Memory> {
    inst.get_memory(&mut *store, "memory")
        .ok_or_else(|| wasmtime::format_err!("the module has no `memory` export"))
}

fn caller_memory(caller: &mut Caller<'_, CallState>) -> wasmtime::Result<Memory> {
    match caller.get_export("memory") {
        Some(Extern::Memory(m)) => Ok(m),
        _ => wasmtime::bail!("the module has no `memory` export"),
    }
}

/// Copy `len` bytes at `ptr` out of guest memory; out of bounds traps the call.
fn read_guest(caller: &mut Caller<'_, CallState>, ptr: i32, len: i32) -> wasmtime::Result<Vec<u8>> {
    let memory = caller_memory(caller)?;
    let (ptr, len) = (ptr as u32 as usize, len as u32 as usize);
    let end = ptr
        .checked_add(len)
        .ok_or_else(|| wasmtime::format_err!("pointer overflow"))?;
    memory
        .data(&*caller)
        .get(ptr..end)
        .map(<[u8]>::to_vec)
        .ok_or_else(|| wasmtime::format_err!("guest pointer out of bounds"))
}

fn deny(caller: &mut Caller<'_, CallState>, cap: &'static str) -> wasmtime::Error {
    caller.data_mut().denied = Some(cap);
    wasmtime::format_err!("capability `{cap}` was not approved")
}

fn linker(engine: &Engine) -> Linker<CallState> {
    let mut linker = Linker::new(engine);
    linker
        .func_wrap(
            "wayhouse",
            "log",
            |mut caller: Caller<'_, CallState>,
             level: i32,
             ptr: i32,
             len: i32|
             -> wasmtime::Result<()> {
                if !caller.data().caps.log {
                    return Err(deny(&mut caller, "log"));
                }
                let st = caller.data_mut();
                st.used_log = true;
                if st.logs.len() >= st.run.max_log_lines {
                    st.logs_dropped += 1;
                    return Ok(());
                }
                // Copy only what will be kept (plus a few bytes so a cut multibyte character is
                // seen), not whatever length the guest claims.
                let len = i32::try_from((len as u32 as usize).min(MAX_LOG_LINE_BYTES + 4))?;
                let raw = read_guest(&mut caller, ptr, len)?;
                let st = caller.data_mut();
                let mut msg = String::from_utf8_lossy(&raw).into_owned();
                if msg.len() > MAX_LOG_LINE_BYTES {
                    let mut cut = MAX_LOG_LINE_BYTES;
                    while !msg.is_char_boundary(cut) {
                        cut -= 1;
                    }
                    msg.truncate(cut);
                }
                let level = match level {
                    0 => LogLevel::Error,
                    1 => LogLevel::Warn,
                    2 => LogLevel::Info,
                    _ => LogLevel::Debug,
                };
                st.logs.push(LogLine { level, msg });
                Ok(())
            },
        )
        .expect("defining wayhouse.log");
    linker
        .func_wrap(
            "wayhouse",
            "state_get",
            |mut caller: Caller<'_, CallState>,
             kptr: i32,
             klen: i32,
             out_ptr: i32,
             out_cap: i32|
             -> wasmtime::Result<i32> {
                if caller.data().caps.state.is_none() {
                    return Err(deny(&mut caller, "state"));
                }
                caller.data_mut().used_state = true;
                let key = read_guest(&mut caller, kptr, klen)?;
                let Ok(key) = String::from_utf8(key) else {
                    return Ok(-1);
                };
                let Some(value) = caller.data().current(&key).cloned() else {
                    return Ok(-1);
                };
                let len = i32::try_from(value.len())?;
                if len <= out_cap {
                    let memory = caller_memory(&mut caller)?;
                    memory.write(&mut caller, out_ptr as u32 as usize, &value)?;
                }
                Ok(len)
            },
        )
        .expect("defining wayhouse.state_get");
    linker
        .func_wrap(
            "wayhouse",
            "state_put",
            |mut caller: Caller<'_, CallState>,
             kptr: i32,
             klen: i32,
             vptr: i32,
             vlen: i32|
             -> wasmtime::Result<i32> {
                let Some(cap) = caller.data().caps.state else {
                    return Err(deny(&mut caller, "state"));
                };
                caller.data_mut().used_state = true;
                // Refuse an oversize key or value before copying it out of guest memory.
                if klen as u32 as usize > MAX_KEY_BYTES || vlen as u32 as usize > cap.max_bytes {
                    return Ok(-1);
                }
                let key = read_guest(&mut caller, kptr, klen)?;
                let value = read_guest(&mut caller, vptr, vlen)?;
                let Ok(key) = String::from_utf8(key) else {
                    return Ok(-1);
                };
                let st = caller.data_mut();
                if key.len() > MAX_KEY_BYTES || st.state_ops >= st.run.max_state_ops {
                    return Ok(-1);
                }
                let existing = st.current(&key).is_some();
                if !existing && st.state_entries >= MAX_STATE_ENTRIES {
                    return Ok(-1);
                }
                let old = st.current(&key).map_or(0, |v| key.len() + v.len());
                let new_total = st.state_bytes - old + key.len() + value.len();
                if new_total > cap.max_bytes {
                    return Ok(-1);
                }
                st.state_ops += 1;
                st.state_entries += usize::from(!existing);
                st.state_bytes = new_total;
                st.puts.insert(key, value);
                Ok(0)
            },
        )
        .expect("defining wayhouse.state_put");
    linker
        .func_wrap(
            "wayhouse",
            "routes_set",
            |mut caller: Caller<'_, CallState>, ptr: i32, len: i32| -> wasmtime::Result<i32> {
                if caller.data().caps.routes.is_none() {
                    return Err(deny(&mut caller, "routes"));
                }
                if usize::try_from(len).map_or(true, |l| l > MAX_ROUTES_DOC) {
                    return Ok(-1);
                }
                let raw = read_guest(&mut caller, ptr, len)?;
                let st = caller.data_mut();
                let cap = st.caps.routes.clone().expect("checked above");
                let parsed: Result<Vec<crate::routes::RouteEntry>, String> =
                    serde_json::from_slice(&raw).map_err(|e| format!("not a route list: {e}"));
                match parsed.and_then(|set| cap.check_set(&set).map(|()| set)) {
                    Ok(mut set) => {
                        set.sort();
                        st.routes = Some(set);
                        Ok(0)
                    }
                    Err(why) => {
                        if st.logs.len() < st.run.max_log_lines {
                            st.logs.push(LogLine {
                                level: LogLevel::Warn,
                                msg: format!("routes_set refused: {why}"),
                            });
                        }
                        Ok(-1)
                    }
                }
            },
        )
        .expect("defining wayhouse.routes_set");
    linker
        .func_wrap(
            "wayhouse",
            "port_routes_set",
            |mut caller: Caller<'_, CallState>, ptr: i32, len: i32| -> wasmtime::Result<i32> {
                if caller.data().caps.port_routes.is_none() {
                    return Err(deny(&mut caller, "port_routes"));
                }
                if usize::try_from(len).map_or(true, |l| l > MAX_ROUTES_DOC) {
                    return Ok(-1);
                }
                let raw = read_guest(&mut caller, ptr, len)?;
                let st = caller.data_mut();
                let cap = st.caps.port_routes.clone().expect("checked above");
                let parsed: Result<Vec<crate::port_routes::PortRouteEntry>, String> =
                    serde_json::from_slice(&raw).map_err(|e| format!("not a port route list: {e}"));
                match parsed.and_then(|set| cap.check_set(&set).map(|()| set)) {
                    Ok(mut set) => {
                        set.sort();
                        st.port_routes = Some(set);
                        Ok(0)
                    }
                    Err(why) => {
                        if st.logs.len() < st.run.max_log_lines {
                            st.logs.push(LogLine {
                                level: LogLevel::Warn,
                                msg: format!("port_routes_set refused: {why}"),
                            });
                        }
                        Ok(-1)
                    }
                }
            },
        )
        .expect("defining wayhouse.port_routes_set");
    linker
        .func_wrap(
            "wayhouse",
            "port_routes_get",
            |mut caller: Caller<'_, CallState>,
             out_ptr: i32,
             out_cap: i32|
             -> wasmtime::Result<i32> {
                if caller.data().caps.port_routes.is_none() {
                    return Err(deny(&mut caller, "port_routes"));
                }
                let st = caller.data_mut();
                if st.port_assignments.is_empty() {
                    return Ok(0);
                }
                if st.port_doc.is_empty() {
                    st.port_doc = serde_json::to_vec(&*st.port_assignments)?;
                }
                let doc = std::mem::take(&mut st.port_doc);
                let len = i32::try_from(doc.len())?;
                if len > out_cap {
                    // Keep it: the guest may retry with room.
                    caller.data_mut().port_doc = doc;
                    return Ok(-1);
                }
                let memory = caller_memory(&mut caller)?;
                memory.write(&mut caller, out_ptr as u32 as usize, &doc)?;
                Ok(len)
            },
        )
        .expect("defining wayhouse.port_routes_get");
    linker
        .func_wrap(
            "wayhouse",
            "backends_get",
            |mut caller: Caller<'_, CallState>,
             out_ptr: i32,
             out_cap: i32|
             -> wasmtime::Result<i32> {
                let Some(cap) = caller.data().caps.backends.clone() else {
                    return Err(deny(&mut caller, "backends"));
                };
                let st = caller.data_mut();
                if st.backends_doc.is_none() {
                    let seen = cap.visible(&st.backend_status);
                    let doc = if seen.is_empty() {
                        Vec::new()
                    } else {
                        serde_json::to_vec(&seen)?
                    };
                    st.backends_doc = Some(Arc::new(doc));
                }
                let doc = st.backends_doc.clone().unwrap_or_default();
                if doc.is_empty() {
                    return Ok(0);
                }
                let len = i32::try_from(doc.len())?;
                if len > out_cap {
                    return Ok(-1);
                }
                let memory = caller_memory(&mut caller)?;
                memory.write(&mut caller, out_ptr as u32 as usize, &doc)?;
                Ok(len)
            },
        )
        .expect("defining wayhouse.backends_get");
    linker
        .func_wrap(
            "wayhouse",
            "fleet_nodes_get",
            |mut caller: Caller<'_, CallState>,
             out_ptr: i32,
             out_cap: i32|
             -> wasmtime::Result<i32> {
                let Some(cap) = caller.data().caps.fleet_nodes.clone() else {
                    return Err(deny(&mut caller, "fleet_nodes"));
                };
                let st = caller.data_mut();
                if st.fleet_doc.is_none() {
                    // Always a document, even before the controller has heard anyone:
                    // `warm: false` is the plugin's cue to change nothing.
                    let doc = serde_json::to_vec(&cap.visible(&st.fleet_nodes))?;
                    st.fleet_doc = Some(Arc::new(doc));
                }
                let doc = st.fleet_doc.clone().unwrap_or_default();
                let len = i32::try_from(doc.len())?;
                if len > out_cap {
                    return Ok(-1);
                }
                let memory = caller_memory(&mut caller)?;
                memory.write(&mut caller, out_ptr as u32 as usize, &doc)?;
                Ok(len)
            },
        )
        .expect("defining wayhouse.fleet_nodes_get");
    linker
        .func_wrap(
            "wayhouse",
            "webhook_respond",
            |mut caller: Caller<'_, CallState>, ptr: i32, len: i32| -> wasmtime::Result<i32> {
                if !caller.data().caps.triggers.on_webhook {
                    return Err(deny(&mut caller, "on_webhook"));
                }
                if usize::try_from(len).map_or(true, |l| l > crate::webhook::MAX_RESPONSE_DOC) {
                    return Ok(-1);
                }
                let raw = read_guest(&mut caller, ptr, len)?;
                let st = caller.data_mut();
                match crate::webhook::parse_response(&raw) {
                    Ok(r) => {
                        st.webhook = Some(r);
                        Ok(0)
                    }
                    Err(why) => {
                        if st.logs.len() < st.run.max_log_lines {
                            st.logs.push(LogLine {
                                level: LogLevel::Warn,
                                msg: format!("webhook_respond refused: {why}"),
                            });
                        }
                        Ok(-1)
                    }
                }
            },
        )
        .expect("defining wayhouse.webhook_respond");
    linker
        .func_wrap(
            "wayhouse",
            "acme_dns_result",
            |mut caller: Caller<'_, CallState>,
             ok: i32,
             ptr: i32,
             len: i32|
             -> wasmtime::Result<i32> {
                if !caller.data().caps.triggers.on_acme_dns {
                    return Err(deny(&mut caller, "on_acme_dns"));
                }
                if !(0..=1).contains(&ok)
                    || usize::try_from(len).map_or(true, |l| l > crate::acme_dns::MAX_MESSAGE_BYTES)
                {
                    return Ok(-1);
                }
                let raw = read_guest(&mut caller, ptr, len)?;
                let Ok(message) = String::from_utf8(raw) else {
                    return Ok(-1);
                };
                caller.data_mut().acme_dns = Some(crate::acme_dns::AcmeDnsAnswer {
                    ok: ok == 1,
                    message,
                });
                Ok(0)
            },
        )
        .expect("defining wayhouse.acme_dns_result");
    linker
        .func_wrap(
            "wayhouse",
            "http_request",
            |mut caller: Caller<'_, CallState>, ptr: i32, len: i32| -> wasmtime::Result<i32> {
                if caller.data().caps.http.is_none() {
                    return Err(deny(&mut caller, "http"));
                }
                caller.data_mut().used_http = true;
                // A refused request must not leave the previous answer for `http_read`.
                caller.data_mut().http_doc.clear();
                if usize::try_from(len).map_or(true, |l| l > MAX_REQUEST_BODY * 2) {
                    return Ok(-1);
                }
                let raw = read_guest(&mut caller, ptr, len)?;
                let st = caller.data_mut();
                let before = st.http_call.calls();
                let doc = match st.http.clone() {
                    Some(engine) => engine.call(&mut st.http_call, &raw),
                    None => br#"{"error":"no network is available to this plugin here"}"#.to_vec(),
                };
                let waited = st.http_call.calls() > before;
                let n = i32::try_from(doc.len())?;
                st.http_doc = doc;
                // A request that may have waited on the network was bounded by the http call
                // budget, not guest CPU: start the guest's deadline over so a slow answer is
                // not cut off after the request already went out (#595). A call refused up
                // front (budget spent) waited for nothing and must not extend the deadline,
                // or a guest looping on http_request would never time out. At most
                // MAX_HTTP_CALLS resets per run.
                if waited {
                    caller
                        .as_context_mut()
                        .set_epoch_deadline(EPOCH_DEADLINE_TICKS);
                }
                Ok(n)
            },
        )
        .expect("defining wayhouse.http_request");
    linker
        .func_wrap(
            "wayhouse",
            "http_read",
            |mut caller: Caller<'_, CallState>,
             out_ptr: i32,
             out_cap: i32|
             -> wasmtime::Result<i32> {
                if caller.data().caps.http.is_none() {
                    return Err(deny(&mut caller, "http"));
                }
                let doc = std::mem::take(&mut caller.data_mut().http_doc);
                let len = i32::try_from(doc.len())?;
                if len > out_cap {
                    // Keep it: the guest may retry with room.
                    caller.data_mut().http_doc = doc;
                    return Ok(-1);
                }
                let memory = caller_memory(&mut caller)?;
                memory.write(&mut caller, out_ptr as u32 as usize, &doc)?;
                Ok(len)
            },
        )
        .expect("defining wayhouse.http_read");
    linker
}
