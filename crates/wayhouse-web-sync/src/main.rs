//! `wayhouse-web-sync` binary: poll the local `wayhouse` admin API, render the `web:`
//! section and load it into Caddy. See `lib.rs`.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use wayhouse_http::live_secret;
use wayhouse_http::rotating::Token;

use clap::Parser;
use tracing_subscriber::EnvFilter;

use wayhouse_web_sync::acme_forward::AcmeForward;
use wayhouse_web_sync::admin_addr::AdminAddr;
use wayhouse_web_sync::caddy::CaddyClient;
use wayhouse_web_sync::source::{self, HttpSource};
use wayhouse_web_sync::sync::{Outcome, Syncer};

#[derive(Parser, Debug)]
#[command(
    name = "wayhouse-web-sync",
    version = wayhouse_http::LONG_VERSION,
    about = "Renders wayhouse's `web:` section into Caddy's configuration (docs/web-proxy.md)"
)]
struct Args {
    /// Base URL of the local `wayhouse` admin API.
    #[arg(long, default_value = "http://127.0.0.1:9900")]
    wayhouse_admin: String,

    /// File holding the bearer token for `wayhouse`'s admin API (`settings.admin.auth_token`).
    #[arg(long, value_name = "PATH")]
    admin_token_file: Option<PathBuf>,

    /// Resolved from `--admin-token-file`, `$CREDENTIALS_DIRECTORY/admin-token` or
    /// `$WAYHOUSE_ADMIN_TOKEN`; never a command-line value, so it stays out of `ps`.
    #[arg(skip)]
    wayhouse_token: Token,

    /// Caddy's admin API: a loopback `ip:port` or a unix socket (`/run/caddy/admin.sock`,
    /// or Caddy's `unix//run/caddy/admin.sock`). It is also written into the document as
    /// `admin.listen`, so Caddy's base configuration must use the same address.
    #[arg(long, default_value = "/run/caddy/admin.sock")]
    caddy_admin: String,

    /// Seconds between reads of `wayhouse` (pool changes and certificate renewals are
    /// picked up at this rate).
    #[arg(long, default_value_t = 5)]
    interval_sec: u64,

    /// Seconds between forced re-sends of an unchanged document, which restores a Caddy
    /// that restarted and lost its configuration. An identical load is a no-op.
    #[arg(long, default_value_t = 60)]
    resend_sec: u64,

    /// Per-request timeout towards `wayhouse` and Caddy.
    #[arg(long, default_value_t = 10)]
    timeout_sec: u64,

    /// Address of `GET /metrics`.
    #[arg(long, default_value = "127.0.0.1:9904")]
    metrics_listen: SocketAddr,

    /// File holding the bearer token `GET /metrics` requires; mandatory for a non-loopback
    /// `--metrics-listen`.
    #[arg(long, value_name = "PATH")]
    metrics_token_file: Option<PathBuf>,

    /// Resolved from `--metrics-token-file`, `$CREDENTIALS_DIRECTORY/web-sync-metrics-token` or
    /// `$WAYHOUSE_WEB_SYNC_METRICS_TOKEN`; never a command-line value.
    #[arg(skip)]
    metrics_token: Token,

    /// Controller nodes that answer ACME HTTP-01 challenges, comma-separated
    /// (`https://c1:7000,https://c2:7000`). When set, `/.well-known/acme-challenge/*` on the
    /// HTTP server is forwarded there for every host (docs/acme.md, "HTTP-01").
    #[arg(long, value_name = "URLS")]
    acme_challenge_upstream: Option<String>,

    /// PEM file (a path on the Caddy side) that signs an https `--acme-challenge-upstream`.
    #[arg(long, requires = "acme_challenge_upstream", value_name = "FILE")]
    acme_challenge_ca_file: Option<String>,

    /// Allow the admin token to go over plain http to a non-loopback `--wayhouse-admin`.
    #[arg(long)]
    allow_insecure_secrets: bool,

    /// PEM file of extra CA certificates to trust when `--wayhouse-admin` is https.
    #[arg(long)]
    ca_file: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = Args::parse();
    args.wayhouse_token =
        live_secret::watch("admin-token", args.admin_token_file.as_deref(), |_| Ok(()))
            .await
            .map_err(anyhow::Error::msg)?;
    args.metrics_token = live_secret::watch(
        "web-sync-metrics-token",
        args.metrics_token_file.as_deref(),
        |v| wayhouse_http::policy::check_secret("--metrics-token", v),
    )
    .await
    .map_err(anyhow::Error::msg)?;
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_env("WAYHOUSE_LOG").unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();
    wayhouse_http::policy::check_exposure(
        "wayhouse-web-sync",
        args.metrics_listen,
        args.metrics_token.is_some(),
        false,
    )
    .map_err(|e| anyhow::anyhow!(e))?;
    if let Some(path) = &args.ca_file {
        let certs = wayhouse_http::init_ca_file(path)?;
        tracing::info!(certs, path = %path.display(), "trusting extra CAs from --ca-file");
    }
    let admin =
        AdminAddr::parse(&args.caddy_admin).map_err(|e| anyhow::anyhow!("--caddy-admin: {e}"))?;

    let prometheus =
        wayhouse_http::metrics::install("wayhouse-web-sync", env!("CARGO_PKG_VERSION"))?;
    let app = wayhouse_http::metrics::router(
        prometheus,
        wayhouse_http::server::BearerAuth::maybe_rotating(args.metrics_token),
    );
    let listener = tokio::net::TcpListener::bind(args.metrics_listen).await?;
    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            tracing::error!(error = %e, "metrics server stopped");
        }
    });

    source::check_transport(
        &args.wayhouse_admin,
        args.wayhouse_token.is_some(),
        args.allow_insecure_secrets,
    )
    .map_err(|e| anyhow::anyhow!(e))?;
    let timeout = Duration::from_secs(args.timeout_sec);
    let source = HttpSource::new(&args.wayhouse_admin, args.wayhouse_token, timeout)?;
    let caddy = CaddyClient::new(admin.clone(), timeout);
    let acme = args
        .acme_challenge_upstream
        .as_deref()
        .map(|urls| AcmeForward::parse(urls, args.acme_challenge_ca_file.as_deref()))
        .transpose()?;
    let mut syncer = Syncer::new(source, caddy, admin).with_acme_forward(acme);
    tracing::info!(
        wayhouse = %args.wayhouse_admin,
        caddy = %args.caddy_admin,
        "wayhouse-web-sync started; waiting for the first good web: section"
    );

    let resend = Duration::from_secs(args.resend_sec);
    let mut last_send = Instant::now();
    let mut tick = tokio::time::interval(Duration::from_secs(args.interval_sec.max(1)));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("shutting down; Caddy keeps its last configuration");
                return Ok(());
            }
        }
        let force = last_send.elapsed() >= resend;
        match syncer.run_once(force).await {
            Outcome::Loaded | Outcome::Unchanged | Outcome::Rejected if force => {
                last_send = Instant::now()
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_never_command_line_values() {
        for flag in ["--wayhouse-token=t", "--admin-token=t", "--metrics-token=t"] {
            assert!(
                Args::try_parse_from(["wayhouse-web-sync", flag]).is_err(),
                "{flag}"
            );
        }
        let a = Args::try_parse_from([
            "wayhouse-web-sync",
            "--admin-token-file=/run/a",
            "--metrics-token-file=/run/m",
        ])
        .unwrap();
        assert_eq!(
            a.admin_token_file.as_deref(),
            Some(std::path::Path::new("/run/a"))
        );
        assert!(a.wayhouse_token.is_none() && a.metrics_token.is_none());
    }
}
