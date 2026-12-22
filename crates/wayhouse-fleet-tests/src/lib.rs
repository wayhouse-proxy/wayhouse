//! Slice 12 (`docs/08-roadmap.md` phase 10+11): fleet integration tests.
//!
//! Every other phase 10+11 slice was verified by a human standing up real
//! `wayhouse` / `wayhouse-controller` / `wayhouse-aggregator` / `wayhouse-ui` processes and
//! driving them over real HTTP (see `HANDOVER.md`'s slice notes). This crate
//! automates exactly that shape of test instead of inventing a new
//! in-process harness: `tests/fleet.rs` spawns the real debug binaries as
//! child processes on `127.0.0.1` with OS-assigned ports, the same way a
//! human (or `wayhouse-bench`'s `concurrency` mode) would from a shell.
//!
//! Deliberately **not** an in-process harness (mocking each binary's
//! `main`): the whole point of slice 12 is to catch the class of bug slices
//! 11e/11f already found live — wire-shape mismatches and behavior that only
//! shows up when the processes actually talk over a socket — and an
//! in-process shortcut would just re-introduce the same blind spot unit
//! tests already have.

use std::io::ErrorKind;
use std::net::TcpListener as StdTcpListener;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use tokio::process::{Child, Command};
use tokio::time::Instant;

/// A valid WireGuard public key that is distinct per `name`: the controller
/// refuses one key under two names, so tests registering several names need
/// several keys. (Not a real key, only well-formed.)
pub fn test_key(name: &str) -> String {
    use std::hash::{Hash, Hasher};
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    name.hash(&mut hasher);
    let h = hasher.finish();
    let head: String = (0..10)
        .map(|i| ALPHABET[((h >> (6 * i)) & 63) as usize] as char)
        .collect();
    format!("{head}AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=")
}

pub mod echo;
pub mod netns;
pub mod tls_front;
pub mod tunnel;

/// `GET url` with the component protocol header, like every wayhouse client.
pub async fn http_get(url: impl reqwest::IntoUrl) -> reqwest::Result<reqwest::Response> {
    wayhouse_http::client().get(url).send().await
}

/// A loopback port nothing listens on and no other caller was given, for a
/// child process to bind a moment later.
///
/// `bind(127.0.0.1:0)` and dropping the listener (the first version of this)
/// let two calls, in this process or in any of the test processes nextest runs
/// side by side, receive the same port, and let an outgoing connection take
/// the port in the window before the child binds it. In a three-replica HA
/// cluster that is not just a failed start: when replica 2 got replica 1's
/// port, `Address already in use` killed replica 2 and its peer URL then
/// reached replica 1, which received its own vote and `append_entries` and hit
/// an openraft assertion (#334).
///
/// So ports come from below the kernel's ephemeral range, where outgoing
/// connections never land, and each is claimed with an exclusive file in a
/// per-user temp dir, which every test process of that user shares. A claim is never
/// released; it expires after [`PORT_CLAIM_TTL`].
pub fn free_port() -> Result<u16> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static CALLS: AtomicU64 = AtomicU64::new(0);

    let (lo, hi) = port_window()?;
    let span = u32::from(hi - lo);
    let dir = port_claim_dir();
    std::fs::create_dir_all(&dir).context("creating the port claim dir")?;

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    std::hash::Hash::hash(
        &(
            std::process::id(),
            CALLS.fetch_add(1, Ordering::Relaxed),
            std::time::SystemTime::now(),
        ),
        &mut hasher,
    );
    let start = (std::hash::Hasher::finish(&hasher) % u64::from(span)) as u32;

    for step in 0..span {
        let port = lo + ((start + step) % span) as u16;
        if !claim_port(&dir.join(port.to_string())) {
            continue;
        }
        // Claimed, but something unrelated may still be listening there.
        if StdTcpListener::bind(("127.0.0.1", port)).is_ok() {
            return Ok(port);
        }
    }
    bail!("no free port left in {lo}..{hi}")
}

/// How long a port stays claimed. Far longer than any test, short enough that
/// the claims of killed runs do not pile up.
const PORT_CLAIM_TTL: Duration = Duration::from_secs(3600);

/// `lo..hi`, strictly below the kernel's ephemeral range (32768 if that cannot
/// be read): from 20000, or 100 ports under the range if it starts lower.
fn port_window() -> Result<(u16, u16)> {
    let hi = std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range")
        .ok()
        .and_then(|s| s.split_whitespace().next()?.parse::<u16>().ok())
        .unwrap_or(32768);
    let lo = 20_000.min(hi.saturating_sub(100)).max(1024);
    ensure!(lo < hi, "no ports below the ephemeral range ({hi}+)");
    Ok((lo, hi))
}

/// Create the claim file; `false` if another caller holds a live claim.
fn claim_port(path: &Path) -> bool {
    for _ in 0..2 {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
        {
            Ok(_) => return true,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                let expired = std::fs::metadata(path)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age > PORT_CLAIM_TTL);
                // Rename before removing: only one of two callers that see the same stale
                // claim wins the rename, so the port cannot end up with both.
                if !expired || !take_stale(path, PORT_CLAIM_TTL) {
                    return false;
                }
            }
            Err(_) => return false,
        }
    }
    false
}

/// Where claims live. Per user: a directory another user created in the shared temp dir would
/// fail every claim.
pub fn port_claim_dir() -> PathBuf {
    std::env::temp_dir().join(format!("wayhouse-fleet-ports-{}", current_uid()))
}

/// Moves a claim older than `ttl` aside and deletes it; `true` only for the caller whose rename
/// won. A late loser of a race may rename the winner's brand-new claim instead; its age gives
/// that away, and the claim is put back. (A third caller that claims the path in that instant
/// still shares the port with the winner; `free_port`'s bind check catches it once the
/// winner's child has bound.)
#[doc(hidden)]
pub fn take_stale(path: &Path, ttl: Duration) -> bool {
    use std::sync::atomic::{AtomicU64, Ordering};
    static ASIDE: AtomicU64 = AtomicU64::new(0);

    let mut aside = path.as_os_str().to_owned();
    aside.push(format!(
        ".stale-{}-{}",
        std::process::id(),
        ASIDE.fetch_add(1, Ordering::Relaxed)
    ));
    let aside = PathBuf::from(aside);
    if std::fs::rename(path, &aside).is_err() {
        return false;
    }
    let expired = std::fs::metadata(&aside)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age > ttl);
    if !expired {
        // `hard_link` fails if the path was claimed again meanwhile, which is fine.
        let _ = std::fs::hard_link(&aside, path);
    }
    let _ = std::fs::remove_file(&aside);
    expired
}

/// The effective user id of this process.
fn current_uid() -> u32 {
    nix::unistd::geteuid().as_raw()
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("workspace root must exist")
}

/// Debug-builds the five fleet binaries once (idempotent — `cargo build`
/// itself no-ops on an unchanged tree; callers don't need to coordinate
/// across tests, cargo's own target-dir lock serializes concurrent callers).
/// Debug, not release: this is a correctness test, not `wayhouse-bench`'s
/// latency harness, and a debug build is much faster to produce in CI.
pub fn build_fleet_bins() -> Result<()> {
    build_bins(&[
        "wayhouse",
        "wayhouse-controller",
        "wayhouse-aggregator",
        "wayhouse-ui",
        "wayhouse-agent",
        "wayhouse-control",
        "wayhouse-certsync",
    ])
}

/// [`build_fleet_bins`] for the tunnel lab, which runs only these three. Also
/// what `make tunnel-e2e` pre-builds, so the build inside the namespace has
/// nothing left to compile.
pub fn build_tunnel_bins() -> Result<()> {
    build_bins(&["wayhouse", "wayhouse-controller", "wayhouse-agent"])
}

/// [`build_fleet_bins`] for the web-proxy e2e (`tests/web.rs`), which runs a real Caddy
/// next to these two.
pub fn build_web_bins() -> Result<()> {
    build_bins(&["wayhouse", "wayhouse-web-sync"])
}

/// The `cargo build` that [`build_tunnel_bins`] runs, for a test that inspects it.
pub fn tunnel_bins_build_command() -> std::process::Command {
    build_command(&["wayhouse", "wayhouse-controller", "wayhouse-agent"])
}

fn build_bins(packages: &[&str]) -> Result<()> {
    let status = build_command(packages)
        .status()
        .with_context(|| format!("running `cargo build` for {packages:?}"))?;
    ensure!(status.success(), "building the fleet binaries failed");
    Ok(())
}

/// The debug binaries the fleet tests spawn honour `WAYHOUSE_TEST_PROTOCOL_MAJOR`
/// and `_MINOR` (`tests/mixed_versions.rs` plays an older peer with them). Every
/// build of those binaries must pass the same flag, or a build without it would
/// replace them mid-run; `make tunnel-e2e` does too.
pub const PROTOCOL_OVERRIDE_FEATURE: [&str; 2] =
    ["--features", "wayhouse-http/test-protocol-override"];

/// A `cargo build` that is a no-op on a tree already built from a shell.
/// `cargo test` sets `CARGO_PKG_*`, `CARGO_MANIFEST_*` and `CARGO_CRATE_NAME`
/// for the test binary; inherited by this nested cargo they differ from the
/// outer build's, so `ring`'s build script (it tracks them with
/// `rerun-if-env-changed`) reruns and `ring` recompiles on every call.
fn build_command(packages: &[&str]) -> std::process::Command {
    let mut cmd = std::process::Command::new("cargo");
    cmd.arg("build")
        .args(packages.iter().flat_map(|p| ["-p", p]))
        .args(PROTOCOL_OVERRIDE_FEATURE)
        .current_dir(workspace_root());
    for (key, _) in std::env::vars_os() {
        let Some(key) = key.to_str() else { continue };
        if key.starts_with("CARGO_PKG_")
            || key.starts_with("CARGO_MANIFEST_")
            || key == "CARGO_CRATE_NAME"
        {
            cmd.env_remove(key);
        }
    }
    cmd
}

pub fn bin_path(name: &str) -> PathBuf {
    workspace_root().join("target/debug").join(name)
}

/// A spawned fleet process, killed on drop so a failing assertion (which
/// unwinds past every `Fleet*` in scope) never leaks a child that would
/// otherwise squat on its port for the rest of the test run.
pub struct Proc {
    name: &'static str,
    child: Child,
    /// Where this process's stdout+stderr go, if captured ([`Proc::spawn_in`]).
    log: Option<tempfile::TempPath>,
}

impl Drop for Proc {
    fn drop(&mut self) {
        if self.child.start_kill().is_err() {
            eprintln!(
                "wayhouse-fleet-tests: {} was already gone on drop",
                self.name
            );
            return;
        }
        // Reap before returning: the process may hold a network namespace (or a
        // port) the caller is about to reuse, and `start_kill` alone only sends
        // the signal.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            match self.child.try_wait() {
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                _ => return,
            }
        }
        eprintln!(
            "wayhouse-fleet-tests: {} did not exit within 5s of SIGKILL",
            self.name
        );
    }
}

/// The binaries take no token on the command line, only `--<name>-file`. Tests keep writing
/// `--auth-token <value>`; this swaps each such pair for a file holding the value.
pub fn secret_files(args: &[String]) -> Vec<String> {
    const SECRETS: [&str; 14] = [
        "--proxy-token",
        "--agent-token",
        "--ui-token",
        "--ha-token",
        "--parent-token",
        "--plugin-overlay-token",
        "--auth-token",
        "--ingest-token",
        "--metrics-token",
        "--instance-token",
        "--controller-token",
        "--aggregator-token",
        "--tunnel-controller-token",
        "--ui-password",
    ];
    let mut out = Vec::with_capacity(args.len());
    let mut it = args.iter().peekable();
    while let Some(a) = it.next() {
        if SECRETS.contains(&a.as_str()) && it.peek().is_some() {
            let value = it.next().expect("peeked");
            let (mut f, path) = tempfile::NamedTempFile::new()
                .expect("secret file")
                .keep()
                .expect("keep secret file");
            std::io::Write::write_all(&mut f, value.as_bytes()).expect("write secret file");
            out.push(format!("{a}-file"));
            out.push(path.display().to_string());
        } else {
            out.push(a.clone());
        }
    }
    out
}

impl Proc {
    fn spawn(name: &'static str, args: &[String]) -> Result<Self> {
        let child = Command::new(bin_path(name))
            .args(secret_files(args))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("spawning {name}"))?;
        Ok(Self {
            name,
            child,
            log: None,
        })
    }

    /// Like [`Proc::spawn`], but optionally inside a network namespace and with
    /// stdout+stderr captured to a temp file ([`Proc::log`]) so a failing
    /// scenario can print what every process said.
    pub fn spawn_in(
        ns: Option<&crate::netns::Ns>,
        name: &'static str,
        args: &[String],
    ) -> Result<Self> {
        Self::spawn_in_env(ns, name, args, &[])
    }

    /// [`Proc::spawn_in`] with extra environment variables for the child (the
    /// `WAYHOUSE_TEST_PROTOCOL_*` overrides of `tests/mixed_versions.rs`).
    pub fn spawn_in_env(
        ns: Option<&crate::netns::Ns>,
        name: &'static str,
        args: &[String],
        envs: &[(&str, String)],
    ) -> Result<Self> {
        let (file, path) = tempfile::NamedTempFile::new()?.into_parts();
        let file2 = file.try_clone()?;
        let mut cmd = match ns {
            // nsenter exec()s the target, so `child.id()` is the binary's pid.
            Some(ns) => {
                let mut c = Command::new("nsenter");
                c.arg(format!("--net={}", ns.ns_path()))
                    .arg("--")
                    .arg(bin_path(name));
                c
            }
            None => Command::new(bin_path(name)),
        };
        let child = cmd
            .envs(envs.iter().map(|(k, v)| (*k, v.as_str())))
            .args(secret_files(args))
            .stdout(Stdio::from(file))
            .stderr(Stdio::from(file2))
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("spawning {name}"))?;
        Ok(Self {
            name,
            child,
            log: Some(path),
        })
    }

    pub fn name(&self) -> &'static str {
        self.name
    }

    /// Everything the process has written so far (empty if not captured).
    pub fn log(&self) -> String {
        self.log
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .unwrap_or_default()
    }

    /// Kill and reap the process now, instead of waiting for `Drop` — used
    /// by the "disconnect" half of a reconnect test, where the test needs to
    /// observe behavior *while* the process is known to be gone.
    pub async fn kill(mut self) -> Result<()> {
        self.child.start_kill().ok();
        let _ = self.child.wait().await;
        Ok(())
    }

    /// `Some(exit code)` if the process has already exited (non-blocking);
    /// `None` if it's still running.
    pub fn exit_code(&mut self) -> Option<i32> {
        self.child.try_wait().ok().flatten().and_then(|s| s.code())
    }
}

/// How long a test waits for a spawned binary to answer `/healthz`. Generous on
/// purpose (#279): a loaded CI runner, or a queue entry building next to other
/// merges, can take far longer than a developer machine to start a process, and
/// a wait that is too short flakes while a long one costs nothing when the
/// binary is up. A real hang still fails, with the URL and the last error.
pub const STARTUP_TIMEOUT: Duration = Duration::from_secs(45);

/// Poll `url` (a plain `GET`) until it returns any HTTP response or
/// `timeout` elapses, retrying every send error. Every fleet binary here
/// serves `GET /healthz` unauthenticated, so this is the uniform "is it up"
/// check.
pub async fn wait_http_up(url: &str, timeout: Duration) -> Result<()> {
    let client = wayhouse_http::client();
    let deadline = Instant::now() + timeout;
    loop {
        match client.get(url).send().await {
            Ok(_) => return Ok(()),
            // Any send error can be a startup race (refused, reset, or an
            // incomplete message while the binary binds), so keep retrying
            // until the deadline and report the last one.
            Err(_) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Err(e) => bail!("{url} never came up within {timeout:?}: {e}"),
        }
    }
}

/// Poll `f` until it returns `Ok(true)` or `timeout` elapses, returning the
/// last error/`false` reason as context. Used for state that isn't just
/// "process is up" (e.g. "instance X shows up in the aggregator's store").
pub async fn wait_until<F, Fut>(mut f: F, timeout: Duration, what: &str) -> Result<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<bool>>,
{
    let deadline = Instant::now() + timeout;
    loop {
        if f().await? {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("timed out after {timeout:?} waiting for: {what}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A minimal, always-valid `wayhouse` config: one admin listener, one TCP
/// listener, one pool with a single (not necessarily reachable) target.
/// Reachability doesn't matter for these tests — nothing here pushes actual
/// game traffic through a pool, only exercises the control-plane surfaces
/// (controller pull, aggregator push, admin API, fan-out).
pub fn minimal_wayhouse_config(admin_port: u16, listen_port: u16, target_port: u16) -> String {
    format!(
        r#"
settings:
  workers: 1
  shutdown_grace_sec: 1
  admin:
    listen: "127.0.0.1:{admin_port}"
pools:
  - name: local
    targets: ["127.0.0.1:{target_port}"]
    balancer: round_robin
    health_check:
      type: tcp_connect
      interval_sec: 60
      timeout_ms: 200
      rise: 1
      fall: 1000
listeners:
  - name: tcp-in
    bind: "127.0.0.1:{listen_port}"
    protocol: tcp
    pool: local
"#
    )
}

/// Like [`minimal_wayhouse_config`], plus `settings.failure_domain` /
/// `settings.gossip` (phase 13, docs/10 "Tier 2") and a caller-chosen
/// `fall` threshold — the one knob the gossip fleet tests vary per instance
/// to create a real, live "this instance's own local view differs from the
/// domain's" scenario without needing to fake any wire data: every instance
/// still runs a real active health check against the same real (unreachable)
/// target, but a high `fall` means *this* instance's own `Backend::observe`
/// never flips its local `healthy` flag, even though it still (truthfully)
/// publishes its raw per-check result into the mesh like everyone else.
#[allow(clippy::too_many_arguments)]
pub fn gossip_wayhouse_config(
    admin_port: u16,
    listen_port: u16,
    target_port: u16,
    gossip_port: u16,
    seed_gossip_port: Option<u16>,
    fall: u32,
    quorum_fraction: f64,
    failure_domain: &str,
    psk: &str,
) -> String {
    let seeds = match seed_gossip_port {
        Some(p) => format!("[\"127.0.0.1:{p}\"]"),
        None => "[]".to_string(),
    };
    format!(
        r#"
settings:
  workers: 1
  shutdown_grace_sec: 1
  admin:
    listen: "127.0.0.1:{admin_port}"
  failure_domain: "{failure_domain}"
  gossip:
    bind: "127.0.0.1:{gossip_port}"
    seeds: {seeds}
    quorum_fraction: {quorum_fraction}
    psk: "{psk}"
pools:
  - name: local
    targets: ["127.0.0.1:{target_port}"]
    balancer: round_robin
    health_check:
      type: tcp_connect
      interval_sec: 1
      timeout_ms: 200
      rise: 1
      fall: {fall}
listeners:
  - name: tcp-in
    bind: "127.0.0.1:{listen_port}"
    protocol: tcp
    pool: local
"#
    )
}

/// A config that fails `wayhouse_config::validate()` on purpose (negative
/// `rise`), for the "bad submission never displaces the current revision"
/// test — this needs to be a *schema* rejection, not a YAML syntax error,
/// so it exercises the same `parse_str` path a good submission takes.
pub fn invalid_wayhouse_config() -> &'static str {
    r#"
settings:
  admin:
    listen: "127.0.0.1:9999"
pools:
  - name: local
    targets: ["127.0.0.1:1"]
    health_check:
      type: tcp_connect
      interval_sec: 2
      timeout_ms: 500
      rise: 0
      fall: 3
listeners:
  - name: tcp-in
    bind: "127.0.0.1:9998"
    protocol: tcp
    pool: local
"#
}

pub struct WayhouseArgs {
    pub config_path: Option<PathBuf>,
    pub controller_url: Option<String>,
    pub controller_token: Option<String>,
    pub aggregator_url: Option<String>,
    pub aggregator_instance: Option<String>,
    pub aggregator_interval_sec: u64,
    /// Further command-line arguments, appended last (e.g. `--ca-file`).
    pub extra: Vec<String>,
}

impl Default for WayhouseArgs {
    fn default() -> Self {
        Self {
            config_path: None,
            controller_url: None,
            controller_token: None,
            aggregator_url: None,
            aggregator_instance: None,
            aggregator_interval_sec: 1,
            extra: Vec::new(),
        }
    }
}

pub fn spawn_wayhouse(args: WayhouseArgs) -> Result<Proc> {
    let mut argv = Vec::new();
    if let Some(p) = &args.config_path {
        argv.push("--config".to_string());
        argv.push(p.display().to_string());
    }
    if let Some(u) = &args.controller_url {
        argv.push("--controller".to_string());
        argv.push(u.clone());
    }
    if let Some(t) = &args.controller_token {
        argv.push("--controller-token".to_string());
        argv.push(t.clone());
    }
    if let Some(u) = &args.aggregator_url {
        argv.push("--aggregator".to_string());
        argv.push(u.clone());
    }
    if let Some(n) = &args.aggregator_instance {
        argv.push("--aggregator-instance".to_string());
        argv.push(n.clone());
    }
    argv.push("--aggregator-interval-sec".to_string());
    argv.push(args.aggregator_interval_sec.to_string());
    argv.extend(args.extra);
    Proc::spawn("wayhouse", &argv)
}

/// A valid cluster keyring (32 bytes, base64) shared by every lab controller and edge.
pub const LAB_SECRET_KEY: &str = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";

/// Seals a fresh tunnel key for origin `name` on the controller at `base` (`token` is its admin
/// token) and returns the `psk_secret` a registration of that origin must name. Retried while an
/// HA cluster is still electing a leader.
pub async fn seal_origin_key(base: &str, token: Option<&str>, name: &str) -> Result<String> {
    seal_key(base, token, name, &wayhouse_enroll::generate_psk()).await
}

/// [`seal_origin_key`] for a key value the caller already holds (an agent's key file).
pub async fn seal_key(base: &str, token: Option<&str>, name: &str, key: &str) -> Result<String> {
    let entry = wayhouse_enroll::psk_secret_name(name);
    let mut url = reqwest::Url::parse(base)?;
    url.path_segments_mut()
        .map_err(|()| anyhow::anyhow!("{base} cannot take a path"))?
        .extend(["secrets", entry.as_str()]);
    let body = serde_json::json!({ "value": key });
    let mut last = String::new();
    for _ in 0..60 {
        let mut req = wayhouse_http::client().put(url.clone());
        if let Some(t) = token {
            req = req.bearer_auth(t);
        }
        let r = req.json(&body).send().await?;
        if r.status().is_success() {
            return Ok(entry);
        }
        last = format!("{} {}", r.status(), r.text().await?);
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    bail!("sealing the tunnel key for {name} on {base} never succeeded: {last}")
}

pub fn spawn_controller(data_dir: &Path, listen_port: u16) -> Result<Proc> {
    Proc::spawn(
        "wayhouse-controller",
        &[
            "--data-dir".to_string(),
            data_dir.display().to_string(),
            "--listen".to_string(),
            format!("127.0.0.1:{listen_port}"),
        ],
    )
}

/// Controller on an arbitrary `host:port` (the tunnel e2e test binds
/// `0.0.0.0` so every namespace can reach it), output captured.
pub fn spawn_controller_on(data_dir: &Path, listen: &str) -> Result<Proc> {
    spawn_controller_with(data_dir, listen, &[])
}

/// Like [`spawn_controller_on`] with extra command-line arguments.
pub fn spawn_controller_with(data_dir: &Path, listen: &str, extra: &[String]) -> Result<Proc> {
    spawn_controller_env(data_dir, listen, extra, &[])
}

/// [`spawn_controller_with`] with environment variables for the child.
pub fn spawn_controller_env(
    data_dir: &Path,
    listen: &str,
    extra: &[String],
    envs: &[(&str, String)],
) -> Result<Proc> {
    let mut args = vec![
        "--data-dir".to_string(),
        data_dir.display().to_string(),
        "--listen".to_string(),
        listen.to_string(),
    ];
    args.extend(extra.iter().cloned());
    // Every origin registers with a sealed tunnel key, so every test controller can seal one.
    if !args
        .iter()
        .any(|a| a == "--secret-key-file" || a == "--plugin-secret-key-file")
    {
        let key = data_dir.join("secret.key");
        std::fs::write(&key, format!("{LAB_SECRET_KEY}\n"))?;
        // The key loaders refuse a group- or world-readable file.
        std::fs::set_permissions(&key, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
        args.extend([
            "--secret-key-file".to_string(),
            key.display().to_string(),
            "--allow-insecure-secrets".to_string(),
        ]);
    }
    // HA refuses to start without a peer token: give those tests a shared one.
    let ha = args.iter().any(|a| a == "--ha-peers" || a == "--ha-join");
    if ha
        && !args
            .iter()
            .any(|a| a == "--ha-token" || a == "--ha-token-file")
    {
        args.extend(["--ha-token".to_string(), "fleet-test-ha-token".to_string()]);
    }
    Proc::spawn_in_env(None, "wayhouse-controller", &args, envs)
}

pub fn spawn_aggregator(listen_port: u16) -> Result<Proc> {
    spawn_aggregator_with(listen_port, &[])
}

/// Like [`spawn_aggregator`] with extra command-line arguments.
pub fn spawn_aggregator_with(listen_port: u16, extra: &[String]) -> Result<Proc> {
    let mut args = vec!["--listen".to_string(), format!("127.0.0.1:{listen_port}")];
    args.extend(extra.iter().cloned());
    // The test fleet runs on loopback; the default rule refuses loopback admin URLs.
    if !args.iter().any(|a| a == "--instance-url-allow") {
        args.extend([
            "--instance-url-allow".to_string(),
            "127.0.0.0/8".to_string(),
        ]);
    }
    Proc::spawn("wayhouse-aggregator", &args)
}

/// True once the port refuses new connections (used after killing a
/// process, to confirm the OS has actually reclaimed the socket before a
/// test tries something that depends on it staying down).
pub async fn port_is_down(port: u16, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        match tokio::net::TcpStream::connect(("127.0.0.1", port)).await {
            Err(e) if e.kind() == ErrorKind::ConnectionRefused => return true,
            _ if Instant::now() >= deadline => return false,
            _ => tokio::time::sleep(Duration::from_millis(25)).await,
        }
    }
}

/// `wayhouse-ui` on `127.0.0.1:listen_port` with extra command-line arguments.
pub fn spawn_ui_with(listen_port: u16, extra: &[String]) -> Result<Proc> {
    let mut args = vec!["--listen".to_string(), format!("127.0.0.1:{listen_port}")];
    args.extend(extra.iter().cloned());
    Proc::spawn("wayhouse-ui", &args)
}

/// The step-up passphrase the enrollment tests sign with (#638). Only its public half is ever
/// handed to a controller.
pub const STEP_UP_PASSPHRASE: &str = "a fleet test step-up passphrase";

/// Writes the step-up public key file for [`STEP_UP_PASSPHRASE`] into `dir` (0600) and returns
/// its path and the key, for `--enroll-step-up-pubkey-file` and [`step_up_assertion`].
pub fn step_up_pubkey_file(dir: &Path) -> Result<(String, wayhouse_enroll::step_up::StepUpKey)> {
    use std::os::unix::fs::PermissionsExt;
    let key = wayhouse_enroll::step_up::StepUpKey::generate(STEP_UP_PASSPHRASE)
        .map_err(anyhow::Error::msg)?;
    let p = dir.join("step-up.pub");
    std::fs::write(&p, key.render())?;
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600))?;
    Ok((p.display().to_string(), key))
}

/// The signed assertion for one mint of `role` named `name` (no limits set).
pub fn step_up_assertion(
    key: &wayhouse_enroll::step_up::StepUpKey,
    role: &str,
    name: &str,
) -> Result<serde_json::Value> {
    use wayhouse_enroll::step_up;
    let signing = step_up::derive(STEP_UP_PASSPHRASE, &key.salt).map_err(anyhow::Error::msg)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let req = step_up::Request {
        role,
        name,
        ttl_secs: None,
        uses: None,
        name_prefix: None,
        parent_url: None,
    };
    Ok(serde_json::to_value(
        step_up::sign(&signing, &req, now).map_err(anyhow::Error::msg)?,
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    /// A binary that is still starting can reset or cut off a request; that
    /// is not a connect error, but `wait_http_up` must keep retrying it.
    #[tokio::test]
    async fn wait_http_up_retries_a_connection_cut_off_mid_request() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/healthz", listener.local_addr().unwrap());
        tokio::spawn(async move {
            // First request: hang up without answering (an incomplete message).
            drop(listener.accept().await.unwrap());
            loop {
                let (mut s, _) = listener.accept().await.unwrap();
                let _ = s
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
                    .await;
            }
        });
        wait_http_up(&url, Duration::from_secs(5)).await.unwrap();
    }
}
