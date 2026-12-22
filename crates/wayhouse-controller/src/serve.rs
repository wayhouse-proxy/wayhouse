//! `wayhouse-controller` binary — see `lib.rs` for the design pointer and slice
//! plan. Slice 1: open the store, serve `/healthz` so the process is already
//! observable the same way `wayhouse` is. Slice 2: `POST`/`GET /config`. Slice 3:
//! `GET /config/subscribe`. Slice 5: revision history/diff/rollback +
//! `--auth-token`.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::routing::get;
use axum::Router;
use clap::Parser;
use tracing_subscriber::EnvFilter;

use crate::adopt::AdoptState;
use crate::api::{self, AppState};
use crate::ha::{self, HaHandle, NodeId as HaNodeId};
use crate::intent::api::IntentState;
use crate::peers::api::PeersState;
use crate::proxy_peers::api::ProxyPeersState;
use crate::role::{Role, RoleHandle};
use crate::store::Store;

#[derive(Parser, Debug)]
#[command(
    name = "wayhouse-controller",
    version = wayhouse_http::LONG_VERSION,
    about = "Tier-1 config/intent controller for a wayhouse fleet (single standalone node — see docs/10)",
    after_help = "First start: `wayhouse-controller init --help` generates the tokens, UI password and TLS certificates."
)]
struct Args {
    /// Directory with this program's settings file (`<program>.json`, written by the UI): its
    /// values fill in the flags this command line does not give. See `wayhouse-settings`.
    #[arg(long, value_name = "DIR")]
    settings_dir: Option<PathBuf>,

    /// Directory for the embedded revision store (created if missing).
    #[arg(long, default_value = "wayhouse-controller-data")]
    data_dir: PathBuf,

    /// Address the controller's API listens on.
    #[arg(long, default_value = "127.0.0.1:9901")]
    listen: SocketAddr,

    /// Bearer token required on every /config* request, at least 16 bytes.
    /// Omit to leave the API open, which is only accepted on a loopback
    /// `--listen` (or with `--insecure-no-auth`). Not a full RBAC/identity
    /// story, just a shared secret (see `wayhouse_http::server`).
    #[arg(long, value_name = "PATH")]
    auth_token_file: Option<std::path::PathBuf>,

    /// Resolved from `--auth-token-file`, `$CREDENTIALS_DIRECTORY/auth-token` or `$WAYHOUSE_AUTH_TOKEN`;
    /// never a command-line value.
    #[arg(skip)]
    auth_token: Option<String>,

    /// Bearer token for proxies: unlocks only what a proxy calls (config fetch and subscribe,
    /// sealed secrets, plugin routes, intent, tunnel peers), so a compromised proxy cannot
    /// administer the fleet. At least 16 bytes. Required with `--auth-token`.
    #[arg(long, value_name = "PATH")]
    proxy_token_file: Option<std::path::PathBuf>,

    /// Resolved from `--proxy-token-file`, `$CREDENTIALS_DIRECTORY/proxy-token` or `$WAYHOUSE_PROXY_TOKEN`;
    /// never a command-line value.
    #[arg(skip)]
    proxy_token: Option<String>,

    /// Bearer token for tunnel agents: unlocks only peer registration and the proxy-peers
    /// stream. At least 16 bytes. Required with `--auth-token`.
    #[arg(long, value_name = "PATH")]
    agent_token_file: Option<std::path::PathBuf>,

    /// Resolved from `--agent-token-file`, `$CREDENTIALS_DIRECTORY/agent-token` or `$WAYHOUSE_AGENT_TOKEN`;
    /// never a command-line value.
    #[arg(skip)]
    agent_token: Option<String>,

    /// Bearer token for the operator console (`wayhouse-ui`): unlocks only the routes the UI
    /// proxies, not sealed secrets, tunnel keys or the machine streams. At least 16 bytes. Needs
    /// `--auth-token`. Without it a `ui` enrollment hands out the admin token.
    #[arg(long, value_name = "PATH")]
    ui_token_file: Option<std::path::PathBuf>,

    /// Resolved from `--ui-token-file`, `$CREDENTIALS_DIRECTORY/ui-token` or `$WAYHOUSE_UI_TOKEN`;
    /// never a command-line value.
    #[arg(skip)]
    ui_token: Option<String>,

    /// Token handed to a redeemed aggregator or proxy enrollment code, so it can accept (or
    /// push) telemetry. The same secret as the aggregator's `--ingest-token`. At least 16 bytes.
    #[arg(long, value_name = "PATH")]
    ingest_token_file: Option<std::path::PathBuf>,

    /// Resolved from `--ingest-token-file`, `$CREDENTIALS_DIRECTORY/ingest-token` or `$WAYHOUSE_INGEST_TOKEN`;
    /// never a command-line value.
    #[arg(skip)]
    ingest_token: Option<String>,

    /// The public half of the step-up key (`wayhouse-controller step-up init` makes it): the
    /// salt and the verifying key, one line. Minting a code for a role that receives the cluster
    /// keyring or the admin token (`proxy`, `ui`, `controller`), or any code with the UI token,
    /// needs an assertion signed with the matching key. The controller holds nothing that can
    /// sign. Without it those mints are refused.
    #[arg(long, value_name = "PATH")]
    enroll_step_up_pubkey_file: Option<std::path::PathBuf>,

    /// Resolved from `--enroll-step-up-pubkey-file`, `$CREDENTIALS_DIRECTORY/enroll-step-up-pubkey`
    /// or `$WAYHOUSE_ENROLL_STEP_UP_PUBKEY`; never a command-line value.
    #[arg(skip)]
    enroll_step_up_pubkey: Option<String>,

    /// Bearer token `GET /metrics` accepts instead of `--auth-token`, at least
    /// 16 bytes, so a Prometheus scraper need not hold the admin token. It
    /// unlocks only `/metrics`. Omitted: `/metrics` is gated by `--auth-token`
    /// like the rest of the API.
    #[arg(long, value_name = "PATH")]
    metrics_token_file: Option<std::path::PathBuf>,

    /// Resolved from `--metrics-token-file`, `$CREDENTIALS_DIRECTORY/metrics-token` or `$WAYHOUSE_METRICS_TOKEN`;
    /// never a command-line value.
    #[arg(skip)]
    metrics_token: Option<String>,

    /// `standalone` (default) accepts writes directly. `slave` never does —
    /// it relays a parent controller's revision stream instead; requires
    /// `--parent-url` (phase 12 slice 1, see `docs/10` "Fleet topology").
    #[arg(long, value_enum, default_value_t = Role::Standalone)]
    role: Role,

    /// Parent controller's base URL — required when `--role slave`.
    #[arg(long)]
    parent_url: Option<String>,

    /// Bearer token this tier presents to its parent's `/config*` API.
    #[arg(long, value_name = "PATH")]
    parent_token_file: Option<std::path::PathBuf>,

    /// Resolved from `--parent-token-file`, `$CREDENTIALS_DIRECTORY/parent-token` or `$WAYHOUSE_PARENT_TOKEN`;
    /// never a command-line value.
    #[arg(skip)]
    parent_token: Option<String>,

    /// This node's own ID within its tier's Raft group. Required with
    /// `--ha-peers` (phase 12 slice 6, see `docs/10` "Intra-tier HA
    /// (design)").
    #[arg(long)]
    ha_node_id: Option<HaNodeId>,

    /// Reads the node id from a file (`ha-node-id`, which `enroll` writes), for a pod that
    /// learns its id when it enrolls. Instead of `--ha-node-id`.
    #[arg(long, value_name = "PATH", conflicts_with = "ha_node_id")]
    ha_node_id_file: Option<std::path::PathBuf>,

    /// The tier's full replica set, `id=host:port` pairs separated by
    /// commas (e.g. `1=127.0.0.1:9901,2=127.0.0.1:9911,3=127.0.0.1:9921`),
    /// identical on every replica. `host:port` is plain HTTP; an entry may
    /// instead be a base URL, `id=https://host[:port]` (e.g. a TLS
    /// terminator in front of that replica; trusts `--ca-file`). Read only
    /// when the cluster is first bootstrapped. Setting this turns on HA: writes
    /// propose a Raft entry instead of writing the store directly, and a
    /// non-leader replica transparently forwards a write to the current
    /// leader. Requires `--ha-node-id`. Combines with `--role slave`: the
    /// Raft leader alone relays the parent's revisions into the group, and
    /// the relay cursor is replicated, so a new leader resumes where the old
    /// one left off.
    #[arg(long, value_delimiter = ',')]
    ha_peers: Vec<String>,

    /// Start as a node that never bootstraps a Raft cluster and waits to be
    /// added (`POST /admin/ha/members` on a running cluster). Use it for a
    /// new or replacement node; mutually exclusive with `--ha-peers`. Needs
    /// `--ha-node-id` and `--ha-token`; restart a joined node with it again.
    #[arg(long)]
    ha_join: bool,

    /// With `--ha-join`: the address the other replicas reach this node on, as `--ha-peers`
    /// takes one (`https://host:port`). The cluster dials it to add this node. Set by
    /// `wayhouse-controller enroll` / `install --systemd`; goes with `--ha-join-via` and the
    /// join proof.
    #[arg(long, value_name = "ADDR")]
    ha_advertise: Option<String>,

    /// With `--ha-join`: the URL of a running replica that is asked to add this node.
    #[arg(long, value_name = "URL")]
    ha_join_via: Option<String>,

    /// File holding the join proof that came with the controller enrollment code.
    #[arg(long, value_name = "PATH")]
    ha_join_proof_file: Option<std::path::PathBuf>,

    /// Resolved from `--ha-join-proof-file`, `$CREDENTIALS_DIRECTORY/ha-join-proof` or
    /// `$WAYHOUSE_HA_JOIN_PROOF`; never a command-line value.
    #[arg(skip)]
    ha_join_proof: Option<String>,

    /// Peer-only shared secret gating `/raft/*` — a separate secret from
    /// `--auth-token` (client-facing), matching every other peer-to-peer
    /// credential in this fleet.
    #[arg(long, value_name = "PATH")]
    ha_token_file: Option<std::path::PathBuf>,

    /// Resolved from `--ha-token-file`, `$CREDENTIALS_DIRECTORY/ha-token` or `$WAYHOUSE_HA_TOKEN`;
    /// never a command-line value.
    #[arg(skip)]
    ha_token: Option<String>,

    /// Allow a non-loopback `--listen` with no `--auth-token`. Without it the
    /// controller refuses that combination at startup. Only for deployments
    /// where the network boundary is the sole access control.
    #[arg(long)]
    insecure_no_auth: bool,

    /// Build a Raft snapshot (and let the log be purged) every this many
    /// log entries. Test-only: fleet tests lower it to exercise catch-up by
    /// snapshot.
    /// Which node's pre-HA registry data seeds a freshly bootstrapped HA
    /// cluster: a node id, or `none` to import nothing. Needed only when more
    /// than one node holds data from before HA (the controller refuses to
    /// guess); give every node the same value, like `--ha-peers`.
    #[arg(long, value_name = "ID|none")]
    ha_import_source: Option<String>,

    #[arg(long, hide = true, default_value_t = ha::SNAPSHOT_AFTER)]
    ha_snapshot_after: u64,

    /// Network tunnel addresses are allocated from: IPv6 `/64` to `/120`, e.g.
    /// `fd49:89c1:4b5e:60::/64`, or IPv4 `/16` to `/30`, e.g. `10.60.0.0/16`.
    /// Omit for pin-only mode: requested addresses are checked for uniqueness
    /// but nothing is allocated. Cannot be combined with `--ha-peers`.
    #[arg(long)]
    tunnel_network: Option<String>,

    /// An allocated tunnel address not re-registered for this long is flagged
    /// `stale` in `GET /tunnel/addresses` and in a daily log warning. Units:
    /// s, m, h, d. `0` disables it.
    #[arg(long, default_value = "14d")]
    tunnel_stale_after: String,

    /// Release a tunnel address (and its registration) whose owner has not
    /// re-registered for this long, as if it had been `DELETE`d. Units: s, m,
    /// h, d; at least 2h. `0` never expires: only an explicit release frees
    /// an address.
    #[arg(long, default_value = "0")]
    tunnel_lease_ttl: String,

    /// Start even though stored tunnel addresses fall outside
    /// `--tunnel-network`, and move each such peer into the network at its
    /// next registration (docs/deep-dive/topics/tunnel-registry.md).
    /// Re-addressing interrupts the peer's traffic until it restarts.
    #[arg(long)]
    tunnel_readdress: bool,

    /// PEM file of extra CA certificates to trust for outbound HTTPS, in
    /// addition to the built-in Mozilla roots.
    #[arg(long)]
    ca_file: Option<PathBuf>,

    /// Serve the plugin API (`/plugins`): upload, approve and manage WASM plugin
    /// installs (docs/plugins.md). Off by default. With `--role slave` the routes answer
    /// `501`. Installs are stored and enabled plugins that declared a timer are ticked;
    /// under `--ha-peers` installs and state are replicated and only the Raft leader
    /// ticks. Module bytes follow the installs to every replica. Installs made on a
    /// standalone controller are not carried over when `--ha-peers` is turned on:
    /// install again.
    #[arg(long)]
    plugins: bool,

    /// Reconcile the plugin installs with this YAML file (`plugins:` list of name, module
    /// sha256, config, enabled and the sha256 of the approved capability set), at start,
    /// on SIGHUP and every 30 s; under `--ha-peers` only the leader does. The file owns
    /// only the installs it creates; `GET /plugins/file/plan` is the dry run
    /// (docs/plugins.md). Needs `--plugins`.
    #[arg(long, requires = "plugins", value_name = "FILE")]
    plugins_file: Option<PathBuf>,

    /// Keyring for plugin secrets: one base64 key of 32 random bytes per line (generate
    /// each with `openssl rand -base64 32`), the last line active, readable by the owner
    /// only. Every controller of a tier needs the same file; the file is re-read when it
    /// changes. Without it (and without `WAYHOUSE_PLUGIN_SECRET_KEY`) the secrets API
    /// answers `409` and plugins that use secret slots are held, not run.
    #[arg(long, alias = "secret-key-file")]
    plugin_secret_key_file: Option<PathBuf>,

    /// Issue and renew ACME certificates for the sites in `/acme/sites` (DNS-01 through a
    /// DNS plugin). Off by default. Needs the secret key above and `--acme-ca`. Design:
    /// `docs/deep-dive/topics/acme.md`.
    #[arg(long, requires = "acme_ca")]
    acme: bool,

    /// The CA: `letsencrypt`, `letsencrypt-staging` or an https:// ACME directory URL. No
    /// default, so nobody gets production rate limits (or untrusted staging certificates) by
    /// accident.
    #[arg(long, value_name = "NAME|URL")]
    acme_ca: Option<String>,

    /// Agree to the CA's terms of service when the cluster's ACME account is created.
    #[arg(long, requires = "acme")]
    acme_accept_tos: bool,

    /// External account binding key id, for CAs that tie accounts to a customer (ZeroSSL,
    /// Google Trust Services, ...). Used once, when the cluster's account is created. Every
    /// replica needs the same flags, like `--acme-ca`.
    #[arg(long, requires_all = ["acme", "acme_eab_hmac_key_file"], value_name = "KID")]
    acme_eab_kid: Option<String>,

    /// File holding the binding's HMAC key as the CA shows it (base64url). Must not be
    /// readable by group or others.
    #[arg(long, requires = "acme_eab_kid", value_name = "FILE")]
    acme_eab_hmac_key_file: Option<PathBuf>,

    /// Allow a secret key (plugin or cluster secrets), or `--acme`, on a plain-HTTP, non-loopback
    /// listener, where secret values and the admin token would cross the network in clear
    /// text. Off by default.
    #[arg(long)]
    allow_insecure_secrets: bool,

    /// Send the `--parent-token` over plain `http://` to a non-loopback parent controller: the
    /// refusal becomes a warning. For a network that is private by construction; the default is
    /// to refuse and use `https://`.
    #[arg(long)]
    allow_insecure_controller: bool,

    /// Let HA replicas talk plain `http://` beyond loopback (`--ha-peers`, `--ha-advertise`,
    /// `--ha-join-via`, `POST /admin/ha/members`): the refusal becomes a warning. The HA token
    /// and all replicated state, sealed secrets included, then cross the network in clear text
    /// and are readable by anyone on the path. Off by default; use `https://`.
    #[arg(long)]
    allow_insecure_ha: bool,

    /// Serve plugin webhooks (`POST /plugins/{id}/hook`) on this separate address. Off by
    /// default; needs `--plugins`. Each install enables its own webhook with its own token
    /// (`POST /plugins/{id}/webhook`). Serve TLS with `--plugin-webhook-tls-cert/-key`: on a
    /// non-loopback address plain HTTP is refused unless `--allow-insecure-secrets`.
    #[arg(long, requires = "plugins")]
    plugin_webhook_listen: Option<SocketAddr>,

    /// PEM certificate chain for `--plugin-webhook-listen`. Re-read when the file changes.
    #[arg(long, requires_all = ["plugin_webhook_listen", "plugin_webhook_tls_key"])]
    plugin_webhook_tls_cert: Option<PathBuf>,

    /// PEM private key for `--plugin-webhook-tls-cert`.
    #[arg(long, requires = "plugin_webhook_tls_cert")]
    plugin_webhook_tls_key: Option<PathBuf>,

    /// Webhook requests per second one source address may make (IPv6 by /64), valid token or not.
    #[arg(long, requires = "plugin_webhook_listen", default_value_t = crate::plugins::hooks::SOURCE_RATE.0, value_parser = positive_rate)]
    plugin_webhook_source_rate: f64,

    /// Burst of `--plugin-webhook-source-rate`.
    #[arg(long, requires = "plugin_webhook_listen", default_value_t = crate::plugins::hooks::SOURCE_RATE.1, value_parser = positive_rate)]
    plugin_webhook_source_burst: f64,

    /// Webhook requests per second one install accepts, over all sources.
    #[arg(long, requires = "plugin_webhook_listen", default_value_t = crate::plugins::hooks::INSTALL_RATE.0, value_parser = positive_rate)]
    plugin_webhook_install_rate: f64,

    /// Burst of `--plugin-webhook-install-rate`.
    #[arg(long, requires = "plugin_webhook_listen", default_value_t = crate::plugins::hooks::INSTALL_RATE.1, value_parser = positive_rate)]
    plugin_webhook_install_burst: f64,

    #[command(flatten)]
    tls: wayhouse_http::tls::TlsArgs,
}

/// A rate or burst: finite and at least 1 per second (a burst of 1 still lets one request in).
fn positive_rate(s: &str) -> Result<f64, String> {
    let v: f64 = s.parse().map_err(|_| format!("{s:?} is not a number"))?;
    if v.is_finite() && (1.0..=1_000_000.0).contains(&v) {
        Ok(v)
    } else {
        Err("must be between 1 and 1000000".into())
    }
}

/// The flags this program takes, for `wayhouse-control` to route its own flags by.
pub fn command() -> clap::Command {
    <Args as clap::CommandFactory>::command()
}

/// The OpenAPI paths of the routes every controller serves besides the config API.
#[derive(utoipa::OpenApi)]
#[openapi(
    paths(healthz, metrics_doc),
    tags((name = "Service", description = "Liveness, metrics and this document.")),
)]
pub(crate) struct ServiceDoc;

#[utoipa::path(
    get, path = "/healthz", tag = "Service",
    summary = "Liveness",
    description = "Answers `ok` while the process is up. It needs no token, so a probe can reach it. It says nothing about \
whether the store or the HA cluster is healthy.",
    security(()),
    responses((status = 200, description = "The text `ok`.", body = String, content_type = "text/plain", example = "ok"))
)]
async fn healthz() -> &'static str {
    "ok"
}

/// Documentation only: the handler is `wayhouse_http::metrics::router`, merged into the app.
#[utoipa::path(
    get, path = "/metrics", tag = "Service",
    summary = "Prometheus metrics",
    description = "The controller's metrics in the Prometheus text format. `--metrics-token-file` names a token that unlocks \
only this route, so a scraper need not hold the admin token; without it the admin token is required.",
    responses((status = 200, description = "Prometheus text format.", body = String, content_type = "text/plain"))
)]
#[allow(dead_code)]
async fn metrics_doc() {}

pub async fn run(argv: Vec<std::ffi::OsString>) -> anyhow::Result<()> {
    let layered = wayhouse_settings::layer(
        "controller",
        &<Args as clap::CommandFactory>::command(),
        argv.clone(),
    );
    let mut args = Args::parse_from(&layered.argv);
    args.metrics_token =
        wayhouse_http::secret_arg::resolve("metrics-token", args.metrics_token_file.as_deref())
            .map_err(anyhow::Error::msg)?;
    args.proxy_token =
        wayhouse_http::secret_arg::resolve("proxy-token", args.proxy_token_file.as_deref())
            .map_err(anyhow::Error::msg)?;
    args.agent_token =
        wayhouse_http::secret_arg::resolve("agent-token", args.agent_token_file.as_deref())
            .map_err(anyhow::Error::msg)?;
    args.ui_token = wayhouse_http::secret_arg::resolve("ui-token", args.ui_token_file.as_deref())
        .map_err(anyhow::Error::msg)?;
    args.ingest_token =
        wayhouse_http::secret_arg::resolve("ingest-token", args.ingest_token_file.as_deref())
            .map_err(anyhow::Error::msg)?;
    args.enroll_step_up_pubkey = wayhouse_http::secret_arg::resolve(
        "enroll-step-up-pubkey",
        args.enroll_step_up_pubkey_file.as_deref(),
    )
    .map_err(anyhow::Error::msg)?;
    args.parent_token =
        wayhouse_http::secret_arg::resolve("parent-token", args.parent_token_file.as_deref())
            .map_err(anyhow::Error::msg)?;
    args.ha_token = wayhouse_http::secret_arg::resolve("ha-token", args.ha_token_file.as_deref())
        .map_err(anyhow::Error::msg)?;
    args.ha_join_proof =
        wayhouse_http::secret_arg::resolve("ha-join-proof", args.ha_join_proof_file.as_deref())
            .map_err(anyhow::Error::msg)?;
    args.auth_token =
        wayhouse_http::secret_arg::resolve("auth-token", args.auth_token_file.as_deref())
            .map_err(anyhow::Error::msg)?;

    if args.role == Role::Slave && args.parent_url.is_none() {
        anyhow::bail!("--role slave requires --parent-url");
    }
    wayhouse_http::bearer::set_allow_insecure_controller(args.allow_insecure_controller);
    ha::peers::set_allow_insecure_ha(args.allow_insecure_ha);
    if let Some(url) = &args.parent_url {
        wayhouse_http::bearer::check_bearer_transport(
            "--parent-url",
            url,
            args.parent_token.is_some(),
            args.allow_insecure_controller,
        )
        .map_err(anyhow::Error::msg)?;
    }
    if let Some(p) = &args.ha_node_id_file {
        args.ha_node_id = Some(ha::read_node_id_file(p).map_err(anyhow::Error::msg)?);
    }
    ha::check_flags(!args.ha_peers.is_empty(), args.ha_join, args.ha_node_id)
        .map_err(|e| anyhow::anyhow!(e))?;
    let join_announce = ha::join::check_flags(
        args.ha_join,
        args.ha_advertise.as_deref(),
        args.ha_join_via.as_deref(),
        args.ha_join_proof.is_some(),
        args.allow_insecure_ha,
    )
    .map_err(|e| anyhow::anyhow!(e))?;
    ha::check_ha_token(
        !args.ha_peers.is_empty() || args.ha_join,
        args.ha_token.as_deref(),
    )
    .map_err(|e| anyhow::anyhow!(e))?;
    wayhouse_http::policy::check_optional_secret("--auth-token", args.auth_token.as_deref())
        .map_err(|e| anyhow::anyhow!(e))?;
    crate::scoped_auth::check(
        args.auth_token.as_deref(),
        args.proxy_token.as_deref(),
        args.agent_token.as_deref(),
        args.ui_token.as_deref(),
    )
    .map_err(|e| anyhow::anyhow!(e))?;
    wayhouse_http::policy::check_optional_secret("--ingest-token", args.ingest_token.as_deref())
        .map_err(anyhow::Error::msg)?;
    let step_up_key = args
        .enroll_step_up_pubkey
        .as_deref()
        .map(wayhouse_enroll::step_up::StepUpKey::parse)
        .transpose()
        .map_err(|e| anyhow::anyhow!("--enroll-step-up-pubkey-file: {e}"))?;
    wayhouse_http::policy::check_optional_secret("--metrics-token", args.metrics_token.as_deref())
        .map_err(|e| anyhow::anyhow!(e))?;
    let (tunnel_network, stale_after) = crate::addresses::resolve_flags(
        args.tunnel_network.as_deref(),
        &args.tunnel_stale_after,
        !args.ha_peers.is_empty() || args.ha_join,
        args.tunnel_readdress,
    )
    .map_err(|e| anyhow::anyhow!(e))?;

    let lease_ttl = crate::addresses::parse_duration(&args.tunnel_lease_ttl)
        .map_err(|e| format!("--tunnel-lease-ttl: {e}"))
        .and_then(|ttl| crate::lease::check_ttl(ttl).map(|()| ttl))
        .map_err(|e| anyhow::anyhow!(e))?;

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_env("WAYHOUSE_LOG").unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .try_init()
        .ok();
    layered.start();
    let prometheus =
        wayhouse_http::metrics::install("wayhouse-controller", env!("CARGO_PKG_VERSION"))?;
    crate::features::publish(&std::collections::BTreeMap::new());
    wayhouse_http::policy::check_exposure(
        "wayhouse-controller",
        args.listen,
        args.auth_token.is_some(),
        args.insecure_no_auth,
    )
    .map_err(|e| anyhow::anyhow!(e))?;
    if let Some(path) = &args.ca_file {
        let certs = wayhouse_http::init_ca_file(path)?;
        tracing::info!(certs, path = %path.display(), "trusting extra CAs from --ca-file");
    }
    // Load (and validate) the serving certificate before anything else starts.
    let tls_cert = args.tls.load()?;
    if args.acme {
        crate::acme::check_listener(
            tls_cert.is_none() && !args.listen.ip().is_loopback(),
            args.allow_insecure_secrets,
        )
        .map_err(|e| anyhow::anyhow!(e))?;
    }
    let plugin_keys = crate::plugins::secrets::load(args.plugin_secret_key_file.as_deref())
        .map_err(|e| anyhow::anyhow!("plugin secret key: {e}"))?;
    if let Some(keys) = &plugin_keys {
        let plain_remote = tls_cert.is_none() && !args.listen.ip().is_loopback();
        if plain_remote && !args.allow_insecure_secrets {
            anyhow::bail!(
                "a secret key on a plain-HTTP, non-loopback --listen would \
                 send secret values in clear text: serve TLS (--tls-cert/--tls-key), listen on \
                 loopback behind a TLS terminator, or pass --allow-insecure-secrets"
            );
        }
        if let Some(path) = &args.plugin_secret_key_file {
            drop(crate::plugins::secrets::spawn_reload(
                keys.clone(),
                path.clone(),
            ));
        }
        tracing::info!(keys = ?keys.current().key_ids(), "secret keyring loaded");
    }
    let plugin_keys = plugin_keys.unwrap_or_default();
    let webhook_tls = match (&args.plugin_webhook_tls_cert, &args.plugin_webhook_tls_key) {
        (Some(cert), Some(key)) => Some(wayhouse_http::tls::ReloadingCert::new(
            wayhouse_http::tls::TlsFiles::new(cert.clone(), key.clone()),
        )?),
        _ => None,
    };
    if let Some(addr) = args.plugin_webhook_listen {
        if webhook_tls.is_none() && !addr.ip().is_loopback() && !args.allow_insecure_secrets {
            anyhow::bail!(
                "--plugin-webhook-listen on a plain-HTTP, non-loopback address would send \
                 webhook tokens in clear text: serve TLS (--plugin-webhook-tls-cert/-key), \
                 listen on loopback behind a TLS terminator, or pass --allow-insecure-secrets"
            );
        }
    }
    let ha_enabled = !args.ha_peers.is_empty() || args.ha_join;
    let import_policy = match args.ha_import_source.as_deref() {
        None => ha::init::ImportPolicy::Auto,
        Some("none") => ha::init::ImportPolicy::None,
        Some(id) => ha::init::ImportPolicy::Source(id.parse().map_err(|_| {
            anyhow::anyhow!("--ha-import-source takes a node id or `none`, not {id:?}")
        })?),
    };
    // Registry data from before HA is set aside (never deleted) before any
    // database opens; the cluster's leader imports one node's copy.
    let pre_ha = if ha_enabled {
        ha::import::LocalPreHa {
            summary: ha::import::set_aside_pre_ha(&args.data_dir)?,
            data_dir: args.data_dir.clone(),
            network: tunnel_network,
        }
    } else {
        ha::import::LocalPreHa::default()
    };

    let store = Arc::new(
        Store::open(&args.data_dir)
            .map_err(|e| anyhow::anyhow!("opening store at {:?}: {e}", args.data_dir))?,
    );
    let current_revision = store
        .current_revision()
        .map_err(|e| anyhow::anyhow!("reading store state: {e}"))?;
    tracing::info!(
        data_dir = %args.data_dir.display(),
        ?current_revision,
        auth = args.auth_token.is_some(),
        role = %args.role,
        "controller store opened"
    );

    // A separate database in its own subdirectory — the intent log
    // (phase 12 slice 3) is content-wise unrelated to config revisions, and
    // keeping it out of the existing `data_dir` root leaves every
    // already-deployed config store's on-disk layout untouched.
    let intent_dir = args.data_dir.join("intent");
    let intent_store = Arc::new(
        Store::open(&intent_dir)
            .map_err(|e| anyhow::anyhow!("opening intent store at {intent_dir:?}: {e}"))?,
    );
    tracing::info!(
        intent_dir = %intent_dir.display(),
        "intent store opened"
    );

    // A third separate database (phase 14 slice 2) — the backend-peers
    // registry is content-wise unrelated to both config and intent.
    let peers_dir = args.data_dir.join("peers");
    let peers_store = Arc::new(
        Store::open(&peers_dir)
            .map_err(|e| anyhow::anyhow!("opening peers store at {peers_dir:?}: {e}"))?,
    );
    tracing::info!(
        peers_dir = %peers_dir.display(),
        "backend-peers store opened"
    );
    // The address book (spec: Controller/State) — its own database like
    // every other registry, shared by both peer registries below.
    let addresses_dir = args.data_dir.join("tunnel-addresses");
    // Under HA the book carries no network of its own: the state machine
    // applies every claim against the network the cluster recorded, so a
    // node's flag never decides an address (see `ha::init`).
    let book_network = if ha_enabled { None } else { tunnel_network };
    let book = crate::addresses::AddressBook::open(&addresses_dir, book_network)
        .map_err(|e| anyhow::anyhow!("opening the address book at {addresses_dir:?}: {e}"))?
        .with_readdress(args.tunnel_readdress);
    // Before any listener binds: a changed network is refused unless the
    // operator opted in, so a mistyped flag never re-addresses anyone.
    // (Not under HA: `--tunnel-readdress` is refused there, and the recorded
    // network, not this flag, decides.)
    let moving = crate::addresses::check_network_change(&book, args.tunnel_readdress)
        .map_err(|e| anyhow::anyhow!(e))?;
    if !moving.is_empty() {
        tracing::warn!(
            "--tunnel-readdress: {} stored tunnel address(es) are outside the network and \
             move at their owner's next registration:\n{}",
            moving.len(),
            crate::addresses::summarize(&moving)
        );
    }
    let book = Arc::new(book);
    match tunnel_network {
        Some(n) => tracing::info!(network = %n, "tunnel address allocation enabled"),
        None => tracing::info!("no --tunnel-network: pin-only tunnel addresses (no allocation)"),
    }
    let mut peers_state = PeersState::new(peers_store, args.auth_token.clone(), book.clone());

    // A fourth separate database (phase 14 slice 7) — the proxy-peers
    // registry, the mirror image of the backend-peers one above (see
    // `crate::proxy_peers`'s module doc for why it's a separate
    // resource rather than folded into `peers`).
    let proxy_peers_dir = args.data_dir.join("proxy-peers");
    let proxy_peers_store =
        Arc::new(Store::open(&proxy_peers_dir).map_err(|e| {
            anyhow::anyhow!("opening proxy-peers store at {proxy_peers_dir:?}: {e}")
        })?);
    tracing::info!(
        proxy_peers_dir = %proxy_peers_dir.display(),
        "proxy-peers store opened"
    );
    let mut proxy_peers_state =
        ProxyPeersState::new(proxy_peers_store, args.auth_token.clone(), book.clone());
    let mut addresses_state = crate::addresses::api::AddressesState::new(
        book.clone(),
        args.auth_token.clone(),
        stale_after,
    );

    // Shared, mutable across `AppState` and `IntentState` — `adopt` flips
    // this one cell and both write gates see it instantly (see
    // `role::RoleHandle`'s doc for why a plain `Role` field per state
    // wouldn't work once adoption exists).
    let role_handle = RoleHandle::new(args.role);
    let mut config_state = AppState::try_new(store, args.auth_token.clone(), role_handle.clone())?;
    let mut intent_state_val =
        IntentState::try_new(intent_store, role_handle.clone(), args.auth_token.clone())?;

    // Intra-tier HA (phase 12 slice 6): one Raft group per tier replicating
    // both the config and intent logs together — see `crate::ha`'s
    // module doc. `None` (no `--ha-peers`, the default `replicas: 1` shape)
    // leaves every write on the exact same direct-to-`Store` path phase
    // 10+11 shipped.
    let ha_handle: Option<HaParts> = if !ha_enabled {
        None
    } else {
        let node_id = args.ha_node_id.expect("checked above");
        let peers = ha::peers::parse_peers(&args.ha_peers)?;
        // This node's own entry is never dialled.
        for node in peers
            .iter()
            .filter(|(id, _)| **id != node_id)
            .map(|(_, n)| n)
        {
            ha::peers::check_peer_transport(&node.addr).map_err(anyhow::Error::msg)?;
        }
        // `--ha-join` leaves `peers` empty: this node never initializes.
        let ha_token: Option<Arc<str>> = args.ha_token.clone().map(Arc::from);

        let ha_dir = args.data_dir.join("ha");
        let db = crate::kv::Db::open(&ha_dir)
            .map_err(|e| anyhow::anyhow!("opening HA store at {ha_dir:?}: {e}"))?;
        let log_store = ha::log_store::LogStore::open(&db)
            .map_err(|e| anyhow::anyhow!("opening raft log at {ha_dir:?}: {e}"))?;
        let state_machine = Arc::new(
            ha::state_machine::StateMachineStore::open(
                &db,
                Arc::new(config_state.clone()),
                Arc::new(intent_state_val.clone()),
                ha::state_machine::Registries {
                    peers: Arc::new(peers_state.clone()),
                    proxy_peers: Arc::new(proxy_peers_state.clone()),
                    book: book.clone(),
                },
            )
            .map_err(|e| anyhow::anyhow!("opening raft state machine meta at {ha_dir:?}: {e}"))?
            .with_pre_ha_notice(node_id, args.data_dir.clone()),
        );

        let cluster = state_machine.cluster().clone();
        let plugin_store = state_machine.plugins().clone();
        let acme_store = state_machine.acme().clone();
        let ui_store = state_machine.ui().clone();
        let network = ha::network::Network::new(ha_token.clone());
        let raft_config = Arc::new(
            ha::raft_config(args.ha_snapshot_after)
                .validate()
                .map_err(|e| anyhow::anyhow!("invalid raft config: {e}"))?,
        );
        let raft = openraft::Raft::new(node_id, raft_config, network, log_store, state_machine)
            .await
            .map_err(|e| anyhow::anyhow!("starting raft: {e}"))?;

        // Bootstrap: every replica in a fresh cluster calls `initialize`
        // with the identical static peer set from `--ha-peers`; `openraft`
        // requires an empty log for it to succeed, so at most one call
        // actually wins the race (the rest error harmlessly once any node's
        // log has content — logged at `debug`, not a real failure). A
        // brief delay gives every peer's HTTP server (this one included)
        // time to come up first.
        // A `--ha-join` node never initializes: it waits to be added.
        if !args.ha_join {
            let bootstrap_raft = raft.clone();
            let members = peers.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(500)).await;
                match bootstrap_raft.initialize(members).await {
                    Ok(()) => tracing::info!("raft cluster initialized"),
                    Err(e) => tracing::debug!(
                        error = %e,
                        "raft initialize was a no-op (already initialized by this node or a \
                         peer, which is the expected outcome for every node but the one that \
                         won the race)"
                    ),
                }
            });
        }

        let handle = Arc::new(HaHandle {
            raft,
            node_id,
            ha_token,
            forward: ha::client::forward_client(ha::client::FORWARD_TIMEOUT),
            pre_ha,
            secret_keys: plugin_keys.clone(),
            // A slave serves only the disabled router, whatever `--plugins` says.
            plugins_enabled: crate::plugins::availability(args.plugins, args.role == Role::Slave)
                .is_ok(),
        });
        // A Raft core that stopped after a storage error leaves this node unable to
        // commit while `/healthz` still answers: exit so the orchestrator restarts
        // it and the other replicas carry on (#303).
        let watched = handle.raft.clone();
        tokio::spawn(async move {
            ha::core_stopped(&watched).await;
            tracing::error!(
                "the raft core stopped (a storage error it cannot recover from); exiting"
            );
            std::process::exit(1);
        });
        config_state = config_state.with_ha(Some(handle.clone()));
        intent_state_val = intent_state_val.with_ha(Some(handle.clone()));
        if args.ha_join {
            tracing::info!(
                node_id,
                "intra-tier HA enabled; waiting to be added to a cluster"
            );
            if let (Some((advertise, via)), Some(proof)) =
                (join_announce.clone(), args.ha_join_proof.clone())
            {
                ha::join::spawn(
                    handle.clone(),
                    ha::join::JoinConfig {
                        via,
                        advertise,
                        proof: zeroize::Zeroizing::new(proof),
                    },
                );
            }
        } else {
            tracing::info!(node_id, peers = ?peers.keys().collect::<Vec<_>>(), "intra-tier HA enabled");
        }
        Some((handle, cluster, plugin_store, acme_store, ui_store))
    };

    // Under HA the registries propose through Raft instead of writing: the
    // state machine's own copies (handed to it above) stay the writers.
    if let Some((handle, cluster, _, _, _)) = &ha_handle {
        let registry_ha = crate::registry::RegistryHa {
            handle: handle.clone(),
            cluster: cluster.clone(),
            local_network: tunnel_network,
        };
        peers_state = peers_state.with_ha(Some(registry_ha.clone()));
        proxy_peers_state = proxy_peers_state.with_ha(Some(registry_ha));
        addresses_state = addresses_state.with_cluster(cluster.clone());
        tokio::spawn(ha::init::initialize_registries(
            handle.clone(),
            cluster.clone(),
            tunnel_network,
            import_policy,
        ));
    }
    // POST /config refuses a document newer than the oldest live proxy
    // understands. Set after the HA wiring above: under HA the liveness window
    // must allow for the hourly `last_seen` touch (#342).
    let schema_source = proxy_peers_state.clone();
    config_state =
        config_state.with_schema_floor(Arc::new(move || schema_source.min_live_config_schema()));
    let leader_handle = ha_handle.as_ref().map(|(h, _, _, _, _)| h.clone());
    let lease_leader = leader_handle.clone();
    tokio::spawn(crate::lease::lease_loop(
        book.clone(),
        peers_state.clone(),
        proxy_peers_state.clone(),
        lease_ttl,
        move || {
            lease_leader
                .as_ref()
                .is_none_or(|h| h.raft.metrics().borrow().current_leader == Some(h.node_id))
        },
    ));
    tokio::spawn(crate::addresses::api::stale_warning_loop(
        book.clone(),
        stale_after,
        move || {
            leader_handle
                .as_ref()
                .is_none_or(|h| h.raft.metrics().borrow().current_leader == Some(h.node_id))
        },
    ));

    // Reverts a config revision nobody confirmed in time (`confirm`): the leader's job, resumed
    // from the stored deadline after a restart or a failover.
    tokio::spawn(crate::api::confirm_loop(config_state.clone()));
    let state = Arc::new(config_state);
    let intent_state = Arc::new(intent_state_val);

    if args.role == Role::Slave {
        let parent_url = args.parent_url.expect("checked above");
        // Without HA, seed from the parent's current revision before
        // serving, same as `wayhouse --controller`'s initial `fetch_current`
        // — a slave starting cold shouldn't serve `404` for however long the
        // first subscribe catch-up takes if the parent already has
        // something. (Under HA the leader's relay seeds through Raft once it
        // is elected.) The intent log has no equivalent seed (see
        // `intent::relay`'s doc) — its relay just subscribes from its stored
        // cursor.
        if state.ha.is_none() {
            if let Err(e) = crate::parent_client::seed_if_cold(
                &parent_url,
                args.parent_token.as_deref(),
                &state,
            )
            .await
            {
                tracing::warn!(
                    error = %e, parent = %parent_url,
                    "could not seed from the parent controller at startup; will keep retrying via subscribe"
                );
            }
        }

        tokio::spawn(crate::parent_client::run(
            parent_url.clone(),
            args.parent_token.clone(),
            state.clone(),
        ));
        tokio::spawn(crate::intent::relay::run(
            parent_url,
            args.parent_token,
            intent_state.clone(),
        ));
    }

    let admin_token: Option<Arc<str>> = args.auth_token.as_deref().map(Arc::from);
    let adopt_state = AdoptState {
        role: role_handle,
        config: state.clone(),
        intent: intent_state.clone(),
        auth_token: args.auth_token.clone().map(Arc::from),
    };

    let (ui_store, ui_ha) = match &ha_handle {
        Some((handle, _, _, _, store)) => (store.clone(), Some(handle.clone())),
        None => (crate::ui_data::UiStore::open(state.store.db())?, None),
    };
    let ui_state = crate::ui_data::api::UiState {
        store: ui_store.clone(),
        auth_token: admin_token.clone(),
        ha: ui_ha,
        keyring: plugin_keys.clone(),
    };
    let mut app = Router::new()
        .route("/healthz", get(healthz))
        .merge(wayhouse_http::metrics::router(
            prometheus,
            wayhouse_http::server::BearerAuth::new(
                args.metrics_token.as_deref().or(admin_token.as_deref()),
            ),
        ))
        .merge(api::router((*state).clone()))
        .merge(crate::intent::api::router((*intent_state).clone()))
        // The guard sits inside the bearer check: only an authenticated call reaches it.
        .merge(
            crate::peers::api::router(peers_state.clone())
                .route_layer(axum::middleware::from_fn_with_state(
                    ui_state.clone(),
                    crate::origin::guard,
                ))
                .route_layer(axum::middleware::from_fn_with_state(
                    wayhouse_http::server::BearerAuth::new(admin_token.as_deref()),
                    wayhouse_http::server::require_bearer,
                )),
        )
        .merge(crate::proxy_peers::api::router(proxy_peers_state))
        .merge(crate::addresses::api::router(
            addresses_state.with_peers(peers_state.clone(), ui_store.clone()),
        ))
        .merge(crate::adopt::router(adopt_state));
    // The plugin store and runner, when plugins are on: ACME's DNS-01 solver calls them.
    #[cfg(feature = "acme")]
    let mut plugin_rt: Option<(
        crate::plugins::PluginStore,
        Arc<crate::plugins::runner::Runner>,
    )> = None;
    app = app.merge(
        match crate::plugins::availability(args.plugins, args.role == Role::Slave) {
            Ok(()) => {
                let host = Arc::new(wayhouse_plugin_host::PluginHost::new(
                    wayhouse_plugin_host::Limits::default(),
                )?);
                let pool = Arc::new(wayhouse_plugin_host::CompilePool::new(
                    host,
                    2,
                    8,
                    Duration::from_secs(30),
                )?);
                // Under HA the state machine's store is the one every replica applies
                // into; otherwise the plugin trees sit next to the config revisions.
                let (store, ha) = match &ha_handle {
                    Some((handle, _, store, _, _)) => (store.clone(), Some(handle.clone())),
                    None => (crate::plugins::PluginStore::open(state.store.db())?, None),
                };
                let runner = crate::plugins::runner::Runner::with_keyring(
                    store.clone(),
                    pool.clone(),
                    ha.clone(),
                    plugin_keys.clone(),
                );
                runner.set_operator_tags(ui_store.clone());
                // Under HA the sweep waits for the state machine to replay the log.
                match &ha {
                    Some(handle) => drop(crate::plugins::peer::spawn_startup_sweep(
                        store.clone(),
                        handle.clone(),
                    )),
                    None => match store.sweep_blobs() {
                        Ok(0) => {}
                        Ok(n) => {
                            tracing::info!(removed = n, "removed plugin modules no install uses");
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "could not sweep orphaned plugin modules");
                        }
                    },
                }
                #[cfg(feature = "acme")]
                {
                    plugin_rt = Some((store.clone(), runner.clone()));
                }
                // Detached on purpose: they run for the life of the process.
                drop(runner.clone().spawn());
                drop(crate::plugins::events::spawn(
                    runner.clone(),
                    store.clone(),
                    state.updates.subscribe(),
                ));
                if let Some(addr) = args.plugin_webhook_listen {
                    let hooks = crate::plugins::hooks::router(
                        crate::plugins::hooks::HookState::new(
                            store.clone(),
                            runner.clone(),
                            ha.clone(),
                        )
                        .with_rates(
                            (
                                args.plugin_webhook_source_rate,
                                args.plugin_webhook_source_burst,
                            ),
                            (
                                args.plugin_webhook_install_rate,
                                args.plugin_webhook_install_burst,
                            ),
                        ),
                    );
                    // GitHub, Stripe and the like cannot do X25519MLKEM768: keep the classical
                    // fallback here, and only here, whatever `--tls-allow-classical-kx` says.
                    let (tls, limits) = (webhook_tls.clone(), args.tls.limits().public_facing());
                    drop(tokio::spawn(async move {
                        if let Err(e) = wayhouse_http::tls::serve(
                            addr,
                            hooks,
                            tls,
                            limits,
                            "wayhouse-controller plugin webhooks",
                        )
                        .await
                        {
                            tracing::error!(error = %e, "the plugin webhook listener stopped");
                        }
                    }));
                }
                let plugins_state = crate::plugins::api::PluginsState {
                    store: store.clone(),
                    pool,
                    runner: runner.clone(),
                    auth_token: admin_token.clone(),
                    ha: ha.clone(),
                    keyring: plugin_keys.clone(),
                };
                let reconciler = args.plugins_file.clone().map(|path| {
                    crate::plugins::declared::Reconciler::new(plugins_state.clone(), path)
                });
                let mut plugin_routes = crate::plugins::api::router(plugins_state);
                if let Some(reconciler) = reconciler {
                    plugin_routes = plugin_routes.merge(crate::plugins::declared::router(
                        reconciler.clone(),
                        admin_token.as_deref(),
                    ));
                    drop(crate::plugins::declared::spawn(reconciler));
                }
                if let Some(handle) = &ha {
                    // Replicas hand each other the module bytes the Raft log leaves out.
                    plugin_routes = plugin_routes
                        .merge(crate::plugins::peer::router(handle, store.clone()))
                        .merge(crate::plugins::hooks::peer_router(handle, runner.clone()));
                    drop(crate::plugins::peer::spawn_sync(store, handle.clone()));
                }
                plugin_routes
            }
            Err(reason) => crate::plugins::api::disabled_router(reason),
        },
    );
    app = app.merge(if args.acme {
        // Without the feature this block is the arm's whole body; `bail!` diverges, so it
        // type-checks as the arm's value although the `cfg(feature)` block is gone.
        #[cfg(not(feature = "acme"))]
        {
            anyhow::bail!(
                "--acme needs a controller built with the `acme` cargo feature; this build leaves it out"
            );
        }
        #[cfg(feature = "acme")]
        {
            let directory_url = crate::acme::check_flags(
                args.acme_ca.as_deref(),
                !plugin_keys.current().is_empty(),
                args.role == Role::Slave,
            )
            .map_err(|e| anyhow::anyhow!(e))?;
            let keyring = plugin_keys.clone();
            let (store, ha) = match &ha_handle {
                Some((handle, _, _, store, _)) => (store.clone(), Some(handle.clone())),
                None => (
                    crate::acme::AcmeStore::open(state.store.db())?,
                    None,
                ),
            };
            let mut ca = wayhouse_acme::AcmeCa::new(&directory_url, args.acme_accept_tos);
            // The CA client has its own TLS stack: a private ACME CA needs `--ca-file` here too.
            if let Some(path) = &args.ca_file {
                // `init_ca_file` above already read and validated this file; the ACME client
                // needs the PEM itself.
                let pem = std::fs::read(path)
                    .map_err(|e| anyhow::anyhow!("--ca-file {}: {e}", path.display()))?;
                ca = ca.with_extra_roots_pem(&pem).map_err(|e| {
                    anyhow::anyhow!("--ca-file {} for the ACME CA: {e}", path.display())
                })?;
            }
            if let (Some(kid), Some(file)) = (&args.acme_eab_kid, &args.acme_eab_hmac_key_file) {
                let hmac = crate::acme::read_eab_key(file)
                    .map_err(|e| anyhow::anyhow!(e))?;
                ca = ca
                    .external_account(kid, &hmac)
                    .map_err(|e| anyhow::anyhow!("--acme-eab-kid: {e}"))?;
                tracing::info!(kid = %kid, "an ACME account, if one has to be created, will use an external account binding");
            }
            // Without plugins there is no DNS provider to call: an order fails with a visible
            // "not available" error, and a site cannot name a plugin (the API says so).
            let solvers: Arc<dyn crate::acme::runner::SolverSource> = match &plugin_rt {
                Some((plugin_store, plugin_runner)) => {
                    Arc::new(crate::acme::dns_plugin::PluginSolvers {
                        store: plugin_store.clone(),
                        runner: plugin_runner.clone(),
                        lookup: Arc::new(
                            crate::acme::dns_plugin::SystemTxt::new()
                                .map_err(|e| anyhow::anyhow!(e))?,
                        ),
                    })
                }
                None => Arc::new(crate::acme::runner::NoSolvers),
            };
            drop(
                crate::acme::runner::Runner::new(
                    store.clone(),
                    ca,
                    &directory_url,
                    solvers,
                    keyring.clone(),
                    ha.clone(),
                    crate::acme::runner::system_clock(),
                )
                .spawn(),
            );
            tracing::info!(ca = %directory_url, "ACME enabled");
            let bundles = crate::acme::bundles::router(
                crate::acme::bundles::BundleState::new(
                    store.clone(),
                    keyring.clone(),
                ),
            );
            let challenges = crate::acme::challenge::router(
                crate::acme::challenge::ChallengeState {
                    store: store.clone(),
                    clock: crate::acme::runner::system_clock(),
                },
            );
            crate::acme::api::router(crate::acme::api::AcmeState {
                store,
                auth_token: admin_token.clone(),
                ha,
                keyring,
                directory_url,
                plugins: plugin_rt.map(|(plugin_store, _)| plugin_store),
            })
            .merge(bundles)
            .merge(challenges)
        }
    } else {
        crate::acme::api::disabled_router(
            "ACME is not enabled on this controller (start it with --acme)",
        )
    });
    tokio::spawn(publish_features(ui_store.clone()));
    app = app
        .merge(crate::enroll::router(
            ui_state.clone(),
            crate::enroll::Grants {
                agent_token: args.agent_token.as_deref().map(std::sync::Arc::from),
                ui_token: args.ui_token.as_deref().map(std::sync::Arc::from),
                proxy_token: args.proxy_token.as_deref().map(std::sync::Arc::from),
                ingest_token: args.ingest_token.as_deref().map(std::sync::Arc::from),
                step_up: step_up_key,
                tunnel_network: args.tunnel_network.as_deref().map(std::sync::Arc::from),
            },
        ))
        .merge(crate::origin::router(ui_state.clone(), peers_state))
        .merge(crate::ui_data::api::router(ui_state));
    if let Some((handle, _, _, _, _)) = ha_handle {
        app = app
            .merge(ha::members::router(handle.clone(), admin_token))
            .merge(crate::plugins::peer::secret_router(&handle))
            .merge(ha::routes::router(handle));
    }

    if let Some(t) = crate::scoped_auth::ScopedTokens::new(
        args.auth_token.as_deref(),
        args.proxy_token.as_deref(),
        args.agent_token.as_deref(),
        args.ui_token.as_deref(),
    ) {
        let t = t.with_origin_tokens(crate::origin::lookup(ui_store.clone()));
        app = app.layer(axum::middleware::from_fn_with_state(
            t,
            crate::scoped_auth::promote,
        ));
    }

    wayhouse_http::tls::serve(
        args.listen,
        app,
        tls_cert,
        args.tls.limits(),
        "wayhouse-controller",
    )
    .await?;

    Ok(())
}

/// Keeps `wayhouse_feature_*` in step with the stored overrides, which can change on any
/// replica and expire without a write.
async fn publish_features(store: crate::ui_data::UiStore) {
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(15));
    loop {
        tick.tick().await;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        match crate::features::active(&store, now) {
            Ok(o) => crate::features::publish(&o),
            Err(e) => tracing::warn!(error = %e, "could not read feature overrides"),
        }
    }
}

/// The HA handle with the replicated stores the state machine owns.
type HaParts = (
    Arc<HaHandle>,
    Arc<ha::cluster_state::ClusterState>,
    crate::plugins::PluginStore,
    crate::acme::AcmeStore,
    crate::ui_data::UiStore,
);

#[cfg(test)]
mod tests {
    #[test]
    fn a_rate_flag_takes_a_finite_number_from_one_up() {
        for good in ["1", "5", "20.5", "1000000"] {
            assert!(super::positive_rate(good).is_ok(), "{good}");
        }
        for bad in ["0", "0.5", "-1", "NaN", "inf", "1e9", "", "fast"] {
            assert!(super::positive_rate(bad).is_err(), "{bad}");
        }
    }

    use clap::Parser;

    use super::Args;

    fn parse(extra: &[&str]) -> Result<Args, clap::Error> {
        Args::try_parse_from(
            ["wayhouse-controller"]
                .into_iter()
                .chain(extra.iter().copied()),
        )
    }

    #[test]
    fn the_eab_flags_come_as_a_pair_and_need_acme() {
        let acme = ["--acme", "--acme-ca", "letsencrypt"];
        let pair = ["--acme-eab-kid", "kid1", "--acme-eab-hmac-key-file", "/k"];
        let with = |extra: &[&str]| parse(&[&acme[..], extra].concat());
        assert!(with(&pair).is_ok());
        assert!(parse(&pair).is_err(), "--acme is required");
        assert!(with(&pair[..2]).is_err(), "the key file is required");
        assert!(with(&pair[2..]).is_err(), "the key id is required");
    }
}
