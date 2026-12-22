//! `wayhouse-aggregator` binary — see `lib.rs` for the design pointer and slice
//! plan. `POST /ingest`, `GET /fleet/*`, intent-verb fan-out
//! (`crate::fanout`), and `--auth-token`/`--instance-token` (slice 10) are
//! all built; `GET /healthz` stays unauthenticated, wired up separately from
//! `api::router`.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::routing::get;
use axum::Router;
use clap::Parser;
use tracing_subscriber::EnvFilter;
use wayhouse_http::live_secret;
use wayhouse_http::policy::check_secret;
use wayhouse_http::rotating::RotatingSecret;

use crate::api::{self, AppState};
use crate::ingest::IngestStore;
use crate::parent_push;

#[derive(Parser, Debug)]
#[command(
    name = "wayhouse-aggregator",
    version = wayhouse_http::LONG_VERSION,
    about = "Fleet read/operational-verb aggregator for a wayhouse fleet (single tier — see docs/10)"
)]
struct Args {
    /// Directory with this program's settings file (`<program>.json`, written by the UI): its
    /// values fill in the flags this command line does not give. See `wayhouse-settings`.
    #[arg(long, value_name = "DIR")]
    settings_dir: Option<PathBuf>,

    /// Address the aggregator's API listens on.
    #[arg(long, default_value = "127.0.0.1:9902")]
    listen: SocketAddr,

    /// Bearer token every request except /healthz must present, at least 16
    /// bytes. Omit to leave this aggregator's own API open, which is only
    /// accepted on a loopback `--listen` (or with `--insecure-no-auth`).
    #[arg(long, value_name = "PATH")]
    auth_token_file: Option<std::path::PathBuf>,

    /// Resolved from `--auth-token-file`, `$CREDENTIALS_DIRECTORY/auth-token` or `$WAYHOUSE_AUTH_TOKEN`;
    /// never a command-line value.

    /// Bearer token `POST /ingest` accepts instead of `--auth-token`, at least
    /// 16 bytes, so the proxies that push telemetry do not hold a credential
    /// that also unlocks `/fleet/*` (including drain and backend edits). It
    /// unlocks only `/ingest`; `--auth-token` then gates `/fleet/*` alone.
    /// Required whenever `--auth-token` is set, and must differ from it.
    #[arg(long, value_name = "PATH")]
    ingest_token_file: Option<std::path::PathBuf>,

    /// Resolved from `--ingest-token-file`, `$CREDENTIALS_DIRECTORY/ingest-token` or `$WAYHOUSE_INGEST_TOKEN`;
    /// never a command-line value.

    /// Which `admin_url` hosts an ingested push may report (the fan-out calls
    /// them with `--instance-token`): an IP/CIDR (`10.0.0.0/8`), a hostname, or
    /// `*.suffix`; repeat or comma-separate. Omitted: the URL's host must be
    /// an IP literal equal to the pushing connection's source address.
    #[arg(long, value_delimiter = ',')]
    instance_url_allow: Vec<String>,

    /// Bearer token `GET /metrics` accepts instead of `--auth-token`, at least
    /// 16 bytes, so a Prometheus scraper need not hold the admin token. It
    /// unlocks only `/metrics`. Omitted: `/metrics` is gated by `--auth-token`
    /// like the rest of the API.
    #[arg(long, value_name = "PATH")]
    metrics_token_file: Option<std::path::PathBuf>,

    /// Resolved from `--metrics-token-file`, `$CREDENTIALS_DIRECTORY/metrics-token` or `$WAYHOUSE_METRICS_TOKEN`;
    /// never a command-line value.

    /// Allow a non-loopback `--listen` with no `--auth-token`. Only for
    /// deployments where the network boundary is the sole access control.
    #[arg(long)]
    insecure_no_auth: bool,

    /// Bearer token this aggregator presents when fanning intent verbs out
    /// to each instance's admin API (`settings.admin.auth_token` on `wayhouse`).
    /// A separate secret from `--auth-token`: one gates calls into this
    /// aggregator, this one is what it presents going out.
    #[arg(long, value_name = "PATH")]
    instance_token_file: Option<std::path::PathBuf>,

    /// Resolved from `--instance-token-file`, `$CREDENTIALS_DIRECTORY/instance-token` or `$WAYHOUSE_INSTANCE_TOKEN`;
    /// never a command-line value.

    /// Parent aggregator's base URL — when set, this tier also pushes its
    /// own merged view up to it (phase 12 slice 2, see `docs/10` "Fleet
    /// topology"). Requires `--tier-name`.
    #[arg(long)]
    parent_url: Option<String>,

    /// This tier's name, used to namespace instances pushed to
    /// `--parent-url` as `"{tier_name}/{instance}"` so two tiers' instances
    /// never collide in the parent's flat store. Required with
    /// `--parent-url`.
    #[arg(long)]
    tier_name: Option<String>,

    /// Send bearer tokens over plain `http://` to a non-loopback host: the `--parent-url`, and
    /// the `admin_url` of each instance (which gets the `--instance-token`). Without it the start
    /// is refused and such an `admin_url` is rejected at ingest. Only for a network that is
    /// private by construction.
    #[arg(long)]
    allow_insecure_controller: bool,

    /// Bearer token this tier presents pushing to `--parent-url`.
    #[arg(long, value_name = "PATH")]
    parent_token_file: Option<std::path::PathBuf>,

    /// Resolved from `--parent-token-file`, `$CREDENTIALS_DIRECTORY/parent-token` or `$WAYHOUSE_PARENT_TOKEN`;
    /// never a command-line value.

    /// How often this tier pushes its merged view to `--parent-url`.
    #[arg(long, default_value_t = 10)]
    parent_push_interval_sec: u64,

    /// PEM file of extra CA certificates to trust for outbound HTTPS, in
    /// addition to the built-in Mozilla roots.
    #[arg(long)]
    ca_file: Option<PathBuf>,

    #[command(flatten)]
    tls: wayhouse_http::tls::TlsArgs,
}

/// `--auth-token` must come with a distinct `--ingest-token`: otherwise the
/// admin token would also push telemetry (and every pusher would hold it).
fn check_ingest_token(auth: Option<&str>, ingest: Option<&str>) -> Result<(), String> {
    match (auth, ingest) {
        (Some(_), None) => Err(
            "--auth-token requires --ingest-token: the proxies that push to /ingest must not \
             hold the token that unlocks /fleet/* (drain, backend edits); give them a separate one"
                .into(),
        ),
        (Some(a), Some(i)) if a == i => {
            Err("--ingest-token must differ from --auth-token, or it separates nothing".into())
        }
        _ => Ok(()),
    }
}

/// The flags this program takes, for `wayhouse-control` to route its own flags by.
pub fn command() -> clap::Command {
    <Args as clap::CommandFactory>::command()
}

/// The OpenAPI paths of the routes outside the fleet API.
#[derive(utoipa::OpenApi)]
#[openapi(paths(healthz, metrics_doc))]
pub(crate) struct ServiceDoc;

#[utoipa::path(
    get, path = "/healthz", tag = "Service",
    summary = "Liveness",
    description = "Answers `ok` while the process is up. It needs no token, so a probe can reach it. It is the aggregator's own liveness, not the fleet's: `GET /fleet/healthz` says when each instance was last heard from.",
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
    description = "The aggregator's metrics in the Prometheus text format. `--metrics-token-file` names a token that unlocks only this route, so a scraper need not hold the admin token; without it the admin token is required.",
    responses((status = 200, description = "Prometheus text format.", body = String, content_type = "text/plain"))
)]
#[allow(dead_code)]
async fn metrics_doc() {}

/// A rotated `--auth-token` or `--ingest-token` may not become the other, or every ingest
/// client would hold the admin token.
fn differs(value: &str, other: Option<&RotatingSecret>) -> Result<(), String> {
    if other.is_some_and(|o| o.accepts(value)) {
        return Err("--ingest-token and --auth-token must differ".to_string());
    }
    Ok(())
}

/// Every token the aggregator holds, each following its source while the process runs.
struct Tokens {
    auth: Option<Arc<RotatingSecret>>,
    ingest: Option<Arc<RotatingSecret>>,
    parent: Option<Arc<RotatingSecret>>,
    metrics: Option<Arc<RotatingSecret>>,
    instance: Option<Arc<RotatingSecret>>,
}

impl Tokens {
    /// Reads them all; a rotation is held to the same rules as the start.
    fn watch(args: &Args) -> Result<Self, String> {
        // The auth check needs the ingest token, which is read after it.
        let ingest_slot = Arc::new(OnceLock::<Arc<RotatingSecret>>::new());
        let other = ingest_slot.clone();
        let auth = live_secret::watch("auth-token", args.auth_token_file.as_deref(), move |v| {
            check_secret("--auth-token", v)?;
            differs(v, other.get().map(|i| &**i))
        })?;
        let admin = auth.clone();
        let ingest = live_secret::watch(
            "ingest-token",
            args.ingest_token_file.as_deref(),
            move |v| {
                check_secret("--ingest-token", v)?;
                differs(v, admin.as_deref())
            },
        )?;
        check_ingest_token(
            auth.as_deref().map(RotatingSecret::signing).as_deref(),
            ingest.as_deref().map(RotatingSecret::signing).as_deref(),
        )?;
        if let Some(i) = &ingest {
            let _ = ingest_slot.set(i.clone());
        }
        Ok(Self {
            auth,
            ingest,
            parent: live_secret::watch("parent-token", args.parent_token_file.as_deref(), |_| {
                Ok(())
            })?,
            metrics: live_secret::watch(
                "metrics-token",
                args.metrics_token_file.as_deref(),
                |v| check_secret("--metrics-token", v),
            )?,
            instance: live_secret::watch(
                "instance-token",
                args.instance_token_file.as_deref(),
                |_| Ok(()),
            )?,
        })
    }
}

pub async fn run(argv: Vec<std::ffi::OsString>) -> anyhow::Result<()> {
    let layered = wayhouse_settings::layer(
        "aggregator",
        &<Args as clap::CommandFactory>::command(),
        argv.clone(),
    );
    let args = Args::parse_from(&layered.argv);
    if args.parent_url.is_some() && args.tier_name.is_none() {
        anyhow::bail!("--parent-url requires --tier-name");
    }
    let tokens = Tokens::watch(&args).map_err(anyhow::Error::msg)?;
    let admin_url_policy = crate::trust::AdminUrlPolicy::new(&args.instance_url_allow)
        .map_err(|e| anyhow::anyhow!("--instance-url-allow: {e}"))?
        .refuse_plain_http(tokens.instance.is_some() && !args.allow_insecure_controller);
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_env("WAYHOUSE_LOG").unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .try_init()
        .ok();
    layered.start();
    if let Some(url) = &args.parent_url {
        wayhouse_http::bearer::check_bearer_transport(
            "--parent-url",
            url,
            tokens.parent.is_some(),
            args.allow_insecure_controller,
        )
        .map_err(|e| anyhow::anyhow!(e))?;
    }
    let prometheus =
        wayhouse_http::metrics::install("wayhouse-aggregator", env!("CARGO_PKG_VERSION"))?;
    wayhouse_http::policy::check_exposure(
        "wayhouse-aggregator",
        args.listen,
        tokens.auth.is_some(),
        args.insecure_no_auth,
    )
    .map_err(|e| anyhow::anyhow!(e))?;
    if let Some(path) = &args.ca_file {
        let certs = wayhouse_http::init_ca_file(path)?;
        tracing::info!(certs, path = %path.display(), "trusting extra CAs from --ca-file");
    }
    // Load (and validate) the serving certificate before anything else starts.
    let tls_cert = args.tls.load()?;

    // No data-dir, no persistence — the store is deliberately in-memory
    // only (see the "stateless and ephemeral by design" note in lib.rs).
    let store = Arc::new(IngestStore::new());
    let state = AppState::new(store)
        .with_auth_token(tokens.auth.clone())
        .with_ingest_token(tokens.ingest)
        .with_admin_url_policy(admin_url_policy)
        .with_instance_token(tokens.instance);

    tracing::info!(
        auth = tokens.auth.is_some(),
        parent = args.parent_url.is_some(),
        "aggregator store initialized"
    );

    if let Some(parent_url) = args.parent_url {
        let cfg = parent_push::PushConfig {
            base_url: parent_url,
            tier_name: args.tier_name.expect("checked above"),
            interval: Duration::from_secs(args.parent_push_interval_sec),
            token: tokens.parent,
        };
        tokio::spawn(parent_push::run(cfg, state.store.clone()));
    }

    let app = Router::new()
        .route("/healthz", get(healthz))
        .merge(wayhouse_http::metrics::router(
            prometheus,
            wayhouse_http::server::BearerAuth::maybe_rotating(tokens.metrics.or(tokens.auth)),
        ))
        .merge(api::router(state));

    wayhouse_http::tls::serve(
        args.listen,
        app,
        tls_cert,
        args.tls.limits(),
        "wayhouse-aggregator",
    )
    .await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{check_ingest_token, differs};
    use wayhouse_http::rotating::RotatingSecret;

    #[test]
    fn a_rotation_may_not_turn_one_token_into_the_other() {
        let other = RotatingSecret::new("the-other-token-012");
        assert!(differs("a-fresh-token-01234", Some(&other)).is_ok());
        assert!(differs("the-other-token-012", Some(&other)).is_err());
        assert!(differs("anything-at-all-0123", None).is_ok());
    }

    #[test]
    fn an_auth_token_needs_its_own_ingest_token() {
        assert!(check_ingest_token(None, None).is_ok());
        assert!(check_ingest_token(None, Some("i")).is_ok());
        assert!(check_ingest_token(Some("a"), Some("i")).is_ok());
        assert!(check_ingest_token(Some("a"), None)
            .unwrap_err()
            .contains("requires --ingest-token"));
        assert!(check_ingest_token(Some("a"), Some("a"))
            .unwrap_err()
            .contains("must differ"));
    }
}
