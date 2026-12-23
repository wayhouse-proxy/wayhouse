//! `wayhouse-ui` binary — see `lib.rs` for the design pointer and slice plan.
//! Slice 11b: session login/logout. Slice 11c: fleet reads + operational
//! verbs proxied to `wayhouse-aggregator`. Slice 11d: the browser WebSocket, fed
//! by a shared subscription to the aggregator's `/fleet/subscribe`. Slice
//! 11e: `wayhouse-controller`'s config API, proxied the same way. Slice 11f:
//! `--static-dir` serves the built React/Vite/TS frontend (`web/`) as a
//! fallback under every route the API doesn't claim — `wayhouse-ui` is the one
//! process, one port an operator's browser ever talks to. Phase 12 slice 8:
//! `--users-file` (multi-operator RBAC) alongside legacy `--ui-password`,
//! and a `--hash-password` mode for populating one.

use std::io::Read;
use std::net::SocketAddr;
use std::path::PathBuf;
use wayhouse_http::live_secret;
use wayhouse_http::policy::check_secret;
use wayhouse_http::rotating::Token;

use axum::routing::get;
use axum::Router;
use clap::Parser;
use tracing_subscriber::EnvFilter;

use crate::api::{self, AppState};

#[derive(Parser, Debug)]
#[command(
    name = "wayhouse-ui",
    version = wayhouse_http::LONG_VERSION,
    about = "Operator dashboard BFF for a wayhouse fleet (docs/10 \"The admin GUI\")"
)]
struct Args {
    /// Directory with this program's settings file (`<program>.json`, written by the UI): its
    /// values fill in the flags this command line does not give. See `wayhouse-settings`.
    #[arg(long, value_name = "DIR")]
    settings_dir: Option<PathBuf>,

    /// Address this UI's own HTTP server listens on.
    #[arg(long, default_value = "127.0.0.1:9903")]
    listen: SocketAddr,

    /// Password required to log in — one shared secret, implicitly `admin`.
    /// Omit to leave the UI open (no login required), which is only accepted
    /// on a loopback `--listen` (or with `--insecure-no-auth`). Mutually
    /// exclusive with `--users-file`.
    #[arg(long, value_name = "PATH")]
    ui_password_file: Option<std::path::PathBuf>,

    /// Resolved from `--ui-password-file`, `$CREDENTIALS_DIRECTORY/ui-password` or `$WAYHOUSE_UI_PASSWORD`;
    /// never a command-line value.
    #[arg(skip)]
    ui_password: Token,

    /// Multi-operator accounts (phase 12 slice 8): a YAML file of
    /// `{username, password_hash, role}` entries — see `crate::users`'s
    /// doc for the shape, and `--hash-password` for producing a hash.
    /// Mutually exclusive with `--ui-password`.
    #[arg(long)]
    users_file: Option<PathBuf>,

    /// Bearer token `GET /metrics` requires, at least 16 bytes. The UI's own
    /// login is a browser session a scraper cannot hold, so `/metrics` has a
    /// token of its own. Omitted: `/metrics` is served only when no login is
    /// configured (an open UI); with a login it is not served at all.
    #[arg(long, value_name = "PATH")]
    metrics_token_file: Option<std::path::PathBuf>,

    /// Resolved from `--metrics-token-file`, `$CREDENTIALS_DIRECTORY/metrics-token` or `$WAYHOUSE_METRICS_TOKEN`;
    /// never a command-line value.
    #[arg(skip)]
    metrics_token: Token,

    /// Allow a non-loopback `--listen` with neither `--ui-password` nor
    /// `--users-file` (an open UI). Only for deployments where the network
    /// boundary is the sole access control.
    #[arg(long)]
    insecure_no_auth: bool,

    /// A browser session ends after this many seconds without a request.
    #[arg(long, default_value_t = 1800)]
    session_idle_timeout_secs: u64,

    /// A browser session ends this many seconds after login, however
    /// active; also the session cookie's `Max-Age`.
    #[arg(long, default_value_t = 43200)]
    session_max_age_secs: u64,

    /// Address or CIDR block (`10.0.0.0/8`) of a reverse proxy in front of this UI (repeat or
    /// comma-separate for several). Only requests from these addresses are believed when they say who the client is
    /// (`X-Forwarded-For`), so the login delay applies per client instead of per proxy. Leave
    /// it unset when clients connect directly: the header can be spoofed.
    #[arg(long, value_delimiter = ',')]
    trusted_proxy: Vec<crate::login_limit::TrustedProxy>,

    /// Most browser sessions held at once; at the cap the oldest is evicted.
    #[arg(long, default_value_t = 1000)]
    max_sessions: usize,

    /// Where SSO sessions are kept: `memory` (this process; a restart signs everyone out and each
    /// replica has its own) or `controller` (shared by every replica, survives a restart; needs
    /// `--controller-url` and `--oidc-issuer`). Password and users-file logins stay in memory.
    #[arg(long, value_enum, default_value_t = SessionStoreKind::Memory)]
    session_store: SessionStoreKind,

    /// Print an argon2 hash for a password read from stdin, then exit —
    /// does not start the server. The intended way to populate a
    /// `--users-file` entry's `password_hash`; never handle a plaintext
    /// password in a config file at rest.
    #[arg(long)]
    hash_password: bool,

    /// `wayhouse-aggregator` base URL (e.g. "http://127.0.0.1:9902") that fleet
    /// reads and operational actions proxy to. Omitted: those routes return
    /// 503.
    #[arg(long)]
    aggregator_url: Option<String>,

    /// Bearer token this UI presents to `--aggregator-url`, if it requires
    /// one (its own `--auth-token`).
    #[arg(long, value_name = "PATH")]
    aggregator_token_file: Option<std::path::PathBuf>,

    /// Resolved from `--aggregator-token-file`, `$CREDENTIALS_DIRECTORY/aggregator-token` or `$WAYHOUSE_AGGREGATOR_TOKEN`;
    /// never a command-line value.
    #[arg(skip)]
    aggregator_token: Token,

    /// `wayhouse-web-sync` metrics base URL (e.g. "http://127.0.0.1:9904"), read by the Web sites
    /// page for the last sync. Omitted: the page says the sync is not connected.
    #[arg(long)]
    web_sync_url: Option<String>,

    /// Bearer token the sync's `/metrics` asks for (`--metrics-token-file` of the sync).
    #[arg(long, value_name = "PATH")]
    web_sync_token_file: Option<std::path::PathBuf>,

    /// Resolved from `--web-sync-token-file`, `$CREDENTIALS_DIRECTORY/web-sync-token` or `$WAYHOUSE_WEB_SYNC_TOKEN`;
    /// never a command-line value.
    #[arg(skip)]
    web_sync_token: Token,

    /// `wayhouse-controller` base URL (e.g. "http://127.0.0.1:9901") that
    /// structural-config actions proxy to. Omitted: those routes return 503.
    #[arg(long)]
    controller_url: Option<String>,

    /// Send bearer tokens over plain `http://` to a non-loopback host. Without it the start is
    /// refused. Only for a network that is private by construction.
    #[arg(long)]
    allow_insecure_controller: bool,

    /// Bearer token this UI presents to `--controller-url`, if it requires
    /// one (its own `--auth-token`).
    #[arg(long, value_name = "PATH")]
    controller_token_file: Option<std::path::PathBuf>,

    /// Resolved from `--controller-token-file`, `$CREDENTIALS_DIRECTORY/controller-token` or `$WAYHOUSE_CONTROLLER_TOKEN`;
    /// never a command-line value.
    #[arg(skip)]
    controller_token: Token,

    /// Admin API base URL of a proxy that runs from a config file (e.g. "http://127.0.0.1:9100"),
    /// for the config editor when there is no `--controller-url`: it reads and saves that proxy's
    /// file (`GET`/`PUT /config/file`; saving needs the proxy's `--allow-config-write`). With a
    /// controller this is not used.
    #[arg(long)]
    proxy_url: Option<String>,

    /// Bearer token of that proxy's admin API (`settings.admin.auth_token`).
    #[arg(long, value_name = "PATH")]
    proxy_token_file: Option<std::path::PathBuf>,

    /// Resolved from `--proxy-token-file`, `$CREDENTIALS_DIRECTORY/proxy-token` or `$WAYHOUSE_PROXY_TOKEN`;
    /// never a command-line value.
    #[arg(skip)]
    proxy_token: Token,

    /// Directory holding the built frontend (`web/`'s `npm run build`
    /// output — `make ui`). Default assumes the process runs from the repo
    /// root, matching every other `cargo run -p ...` example in this repo.
    /// A missing directory doesn't fail startup — requests for it just 404,
    /// same as running `wayhouse-ui` for its API alone (as every test in this
    /// crate does).
    #[arg(long, default_value = "crates/wayhouse-ui/web/dist")]
    static_dir: PathBuf,

    /// PEM file of extra CA certificates to trust for outbound HTTPS, in
    /// addition to the built-in Mozilla roots.
    #[arg(long)]
    ca_file: Option<PathBuf>,

    /// JSON file remembering the sniffer registries added in the UI. Omitted: the
    /// list lives in memory only and changes are lost on restart (the Sniffers
    /// page says so). Written atomically, mode 0600.
    #[arg(long)]
    registries_file: Option<PathBuf>,

    /// Do not list the official sniffer registry by default (operators can still
    /// add it, or any other, by URL).
    #[arg(long)]
    no_default_registry: bool,

    /// Signed release feed that tells the console a newer wayhouse release exists (checked
    /// once a day, report only; nothing is downloaded or installed). An empty value turns the
    /// check off, for an air-gapped install.
    #[arg(long, default_value = crate::release_watch::DEFAULT_FEED_URL)]
    release_feed_url: String,

    /// Single sign-on (OpenID Connect): the identity provider's issuer URL, e.g.
    /// `https://auth.example.com/realms/ops`. Needs `--oidc-client-id`, `--oidc-public-url` and
    /// `--oidc-role-map`. The password login stays as the break-glass login unless `--oidc-only`.
    #[arg(long)]
    oidc_issuer: Option<String>,

    /// Several identity providers instead of the single one set by `--oidc-issuer`: a YAML file
    /// with a `providers:` list (name, issuer, client_id, role_map, ...; see the single sign-on
    /// chapter). Each gets its own button and `/ui/oidc/<name>/callback`. Use either this or
    /// `--oidc-issuer`. Shared settings (`--oidc-public-url`, `--oidc-state-key-file`, ...) stay flags.
    #[arg(long, value_name = "PATH")]
    oidc_providers_file: Option<PathBuf>,

    /// Client id this UI is registered under at the identity provider.
    #[arg(long)]
    oidc_client_id: Option<String>,

    /// File holding the client secret. Omitted: a public client (PKCE only), if the provider allows it.
    #[arg(long, value_name = "PATH")]
    oidc_client_secret_file: Option<PathBuf>,

    /// Resolved from `--oidc-client-secret-file` or `$CREDENTIALS_DIRECTORY/oidc-client-secret`;
    /// never a command-line value.
    #[arg(skip)]
    oidc_client_secret: Option<String>,

    /// Scopes to ask for besides `openid`.
    #[arg(long, value_delimiter = ',', default_value = "profile,email")]
    oidc_scopes: Vec<String>,

    /// How browsers reach this UI (`https://ui.example.com`). The provider's redirect URI is this
    /// plus `/ui/oidc/callback`. Must be https, except on localhost.
    #[arg(long)]
    oidc_public_url: Option<String>,

    /// File with 32 or more random bytes that seals the sign-in cookie. Give the same file to every
    /// UI instance; repeat the flag during a rotation (the first seals, all open). Omitted: a random
    /// key per process, fine for one instance.
    #[arg(long, value_name = "PATH")]
    oidc_state_key_file: Vec<PathBuf>,

    /// Claim in the ID token that lists the user's groups.
    #[arg(long, default_value = "groups")]
    oidc_groups_claim: String,

    /// Which group gets which role: `admin=wayhouse-admins,operator=wayhouse-ops,viewer=wayhouse-viewers`.
    /// The highest matching role wins; a user in none of the groups is refused.
    #[arg(long, value_delimiter = ',')]
    oidc_role_map: Vec<String>,

    /// Claim shown as the user's name in audit lines (the `sso:` prefix is added).
    #[arg(long, default_value = "preferred_username")]
    oidc_display_claim: String,

    /// An SSO session ends this many seconds after sign-in (never longer than `--session-max-age-secs`).
    #[arg(long, default_value_t = 28800)]
    oidc_session_max_age_secs: u64,

    /// Seconds of clock difference to the identity provider that are tolerated (at most 300).
    #[arg(long, default_value_t = 60)]
    oidc_clock_skew_secs: u64,

    /// YAML allow-list (`users:` of `{iss, sub}` or `{email}` entries, optionally with a lower
    /// `role`). With it, a user must be listed as well as be in a mapped group. Re-read on SIGHUP.
    #[arg(long, value_name = "PATH")]
    oidc_allow_file: Option<PathBuf>,

    /// Run with SSO as the only login. Without it, a configured SSO requires `--users-file` or
    /// `--ui-password-file` too, so a broken identity provider cannot lock everyone out.
    #[arg(long)]
    oidc_only: bool,

    /// Allow an `http://` issuer on a loopback address. For trying SSO out locally.
    #[arg(long)]
    oidc_allow_insecure_loopback: bool,

    #[command(flatten)]
    tls: wayhouse_http::tls::TlsArgs,
}

/// Re-reads the allow-file on `SIGHUP`. A file that no longer parses keeps the old list.
#[cfg(unix)]
fn spawn_allow_reload(providers: Vec<std::sync::Arc<crate::oidc::Oidc>>) {
    use tokio::signal::unix::{signal, SignalKind};
    let Ok(mut hup) = signal(SignalKind::hangup()) else {
        return;
    };
    tokio::spawn(async move {
        while hup.recv().await.is_some() {
            for oidc in &providers {
                if let Err(e) = oidc.reload_allow() {
                    tracing::error!(error = %e, provider = oidc.name().unwrap_or(""), "SIGHUP: the SSO allow-file was not reloaded, the old list stays");
                }
            }
        }
    });
}

#[cfg(not(unix))]
fn spawn_allow_reload(_providers: Vec<std::sync::Arc<crate::oidc::Oidc>>) {}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum SessionStoreKind {
    Memory,
    Controller,
}

/// The SSO providers from the flags (one) or the providers file (one or more); none when neither
/// `--oidc-issuer` nor `--oidc-providers-file` is set.
fn build_oidc(args: &Args, local_login: bool) -> anyhow::Result<Vec<crate::oidc::Oidc>> {
    if args.oidc_issuer.is_some() && args.oidc_providers_file.is_some() {
        anyhow::bail!("use either --oidc-issuer or --oidc-providers-file, not both");
    }
    if args.oidc_issuer.is_none() && args.oidc_providers_file.is_none() {
        if args.oidc_only
            || args.oidc_client_id.is_some()
            || args.oidc_public_url.is_some()
            || args.oidc_client_secret_file.is_some()
            || !args.oidc_state_key_file.is_empty()
            || args.oidc_allow_file.is_some()
            || !args.oidc_role_map.is_empty()
        {
            anyhow::bail!(
                "--oidc-* flags are set but neither --oidc-issuer nor --oidc-providers-file is"
            );
        }
        return Ok(Vec::new());
    }
    let need = |v: &Option<String>, flag: &str| {
        v.clone()
            .ok_or_else(|| anyhow::anyhow!("single sign-on needs {flag}"))
    };
    let shared =
        |name: Option<String>, issuer: String| -> anyhow::Result<crate::oidc::OidcConfig> {
            Ok(crate::oidc::OidcConfig {
                name,
                issuer,
                client_id: String::new(),
                client_secret: None,
                scopes: Vec::new(),
                public_url: need(&args.oidc_public_url, "--oidc-public-url")?,
                groups_claim: String::new(),
                role_map: Vec::new(),
                display_claim: String::new(),
                session_max_age: std::time::Duration::from_secs(args.oidc_session_max_age_secs),
                clock_skew: std::time::Duration::from_secs(args.oidc_clock_skew_secs),
                allow_insecure_loopback: args.oidc_allow_insecure_loopback,
                state_keys: crate::oidc::load_state_keys(&args.oidc_state_key_file)?,
                allow_file: None,
            })
        };
    let mut cfgs = Vec::new();
    if let Some(issuer) = args.oidc_issuer.clone() {
        let mut cfg = shared(None, issuer)?;
        cfg.client_id = need(&args.oidc_client_id, "--oidc-client-id")?;
        cfg.client_secret = args.oidc_client_secret.clone();
        cfg.scopes = args.oidc_scopes.clone();
        cfg.groups_claim = args.oidc_groups_claim.clone();
        cfg.role_map = crate::oidc::parse_role_map(&args.oidc_role_map)?;
        cfg.display_claim = args.oidc_display_claim.clone();
        cfg.allow_file = args.oidc_allow_file.clone();
        cfgs.push(cfg);
    } else if let Some(path) = &args.oidc_providers_file {
        if args.oidc_client_id.is_some()
            || args.oidc_client_secret_file.is_some()
            || !args.oidc_role_map.is_empty()
            || args.oidc_allow_file.is_some()
            || args.oidc_scopes != ["profile", "email"]
            || args.oidc_groups_claim != "groups"
            || args.oidc_display_claim != "preferred_username"
        {
            anyhow::bail!("with --oidc-providers-file, set the client, scopes, claims, role map and allow-file per provider in that file");
        }
        for e in crate::oidc_providers::load(path)? {
            let mut cfg = shared(Some(e.name.clone()), e.issuer)?;
            cfg.client_id = e.client_id;
            // Only the file named here: the single-provider fallbacks (`$CREDENTIALS_DIRECTORY`)
            // would hand one provider's secret to every other.
            cfg.client_secret = match &e.client_secret_file {
                Some(f) => wayhouse_http::secret_arg::resolve("oidc-client-secret", Some(f))
                    .map_err(anyhow::Error::msg)?,
                None => None,
            };
            cfg.scopes = e.scopes;
            cfg.groups_claim = e.groups_claim;
            cfg.role_map = crate::oidc::parse_role_map(&e.role_map)?;
            cfg.display_claim = e.display_claim;
            cfg.allow_file = e.allow_file;
            cfgs.push(cfg);
        }
    }
    let mut out = Vec::new();
    for cfg in cfgs {
        let label = cfg.name.clone().unwrap_or_else(|| "--oidc-issuer".into());
        cfg.validate(local_login, args.oidc_only)
            .map_err(|e| anyhow::anyhow!("provider {label}: {e}"))?;
        let oidc = crate::oidc::Oidc::new(cfg);
        oidc.reload_allow()?;
        out.push(oidc);
    }
    Ok(out)
}

/// The flags this program takes, for `wayhouse-control` to route its own flags by.
pub fn command() -> clap::Command {
    <Args as clap::CommandFactory>::command()
}

pub async fn run(argv: Vec<std::ffi::OsString>) -> anyhow::Result<()> {
    let layered = wayhouse_settings::layer(
        "ui",
        &<Args as clap::CommandFactory>::command(),
        argv.clone(),
    );
    let mut args = Args::parse_from(&layered.argv);
    if args.hash_password {
        // No server, no logging setup — a one-shot CLI utility mode.
        let mut password = String::new();
        std::io::stdin().read_to_string(&mut password)?;
        println!("{}", crate::users::hash_password(password.trim_end()));
        return Ok(());
    }

    args.ui_password = live_secret::watch("ui-password", args.ui_password_file.as_deref(), |v| {
        check_secret("--ui-password", v)
    })
    .await
    .map_err(anyhow::Error::msg)?;
    args.metrics_token =
        live_secret::watch("metrics-token", args.metrics_token_file.as_deref(), |v| {
            check_secret("--metrics-token", v)
        })
        .await
        .map_err(anyhow::Error::msg)?;
    for (name, file, token) in [
        (
            "aggregator-token",
            &args.aggregator_token_file,
            &mut args.aggregator_token,
        ),
        (
            "web-sync-token",
            &args.web_sync_token_file,
            &mut args.web_sync_token,
        ),
        (
            "controller-token",
            &args.controller_token_file,
            &mut args.controller_token,
        ),
        ("proxy-token", &args.proxy_token_file, &mut args.proxy_token),
    ] {
        *token = live_secret::watch(name, file.as_deref(), |_| Ok(()))
            .await
            .map_err(anyhow::Error::msg)?;
    }
    args.oidc_client_secret = wayhouse_http::secret_arg::resolve(
        "oidc-client-secret",
        args.oidc_client_secret_file.as_deref(),
    )
    .map_err(anyhow::Error::msg)?;

    if args.ui_password.is_some() && args.users_file.is_some() {
        anyhow::bail!("--ui-password-file and --users-file are mutually exclusive");
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_env("WAYHOUSE_LOG").unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .try_init()
        .ok();
    layered.start();
    for (flag, url, token) in [
        (
            "--controller-url",
            &args.controller_url,
            &args.controller_token,
        ),
        (
            "--aggregator-url",
            &args.aggregator_url,
            &args.aggregator_token,
        ),
        ("--web-sync-url", &args.web_sync_url, &args.web_sync_token),
        ("--proxy-url", &args.proxy_url, &args.proxy_token),
    ] {
        if let Some(url) = url {
            wayhouse_http::bearer::check_bearer_transport(
                flag,
                url,
                token.is_some(),
                args.allow_insecure_controller,
            )
            .map_err(|e| anyhow::anyhow!(e))?;
        }
    }
    let prometheus = wayhouse_http::metrics::install("wayhouse-ui", env!("CARGO_PKG_VERSION"))?;
    wayhouse_http::policy::check_exposure(
        "wayhouse-ui",
        args.listen,
        args.ui_password.is_some()
            || args.users_file.is_some()
            || args.oidc_issuer.is_some()
            || args.oidc_providers_file.is_some(),
        args.insecure_no_auth,
    )
    .map_err(|e| anyhow::anyhow!(e))?;
    if let Some(path) = &args.ca_file {
        let certs = wayhouse_http::init_ca_file(path)?;
        tracing::info!(certs, path = %path.display(), "trusting extra CAs from --ca-file");
    }
    // Load (and validate) the serving certificate before anything else starts.
    let tls_cert = args.tls.load()?;

    for p in args.trusted_proxy.iter().filter(|p| p.is_wide()) {
        tracing::warn!(
            block = %p,
            "--trusted-proxy covers a very wide block; anyone who can reach this UI from inside it can pick their own login-throttle address. Use the proxy's own address or a narrow subnet"
        );
    }
    let local_login = args.ui_password.is_some() || args.users_file.is_some();
    let oidc = build_oidc(&args, local_login)?;
    if args.session_store == SessionStoreKind::Controller
        && (args.controller_url.is_none() || oidc.is_empty())
    {
        anyhow::bail!("--session-store controller needs --controller-url and single sign-on");
    }
    if args.session_store == SessionStoreKind::Controller && args.oidc_state_key_file.is_empty() {
        tracing::warn!(
            "--session-store controller without --oidc-state-key-file: sign-out at the provider only works on the instance (and run) that signed the user in; give every instance the same key file"
        );
    }
    if args.session_store == SessionStoreKind::Controller && args.oidc_only && !local_login {
        tracing::warn!(
            "--oidc-only with --session-store controller: a new sign-in needs every controller up, so with one down nobody can sign in. Keep a users file or password as the way back in"
        );
    }
    let login_required = local_login || !oidc.is_empty();
    let mut state = AppState::new(args.ui_password)
        // Open mode on a loopback bind is the DNS-rebinding setting: only answer
        // requests addressed to a loopback name. (`--insecure-no-auth` on another
        // address has no name to check against.)
        .with_loopback_host_only(!login_required && args.listen.ip().is_loopback())
        .with_secure_cookie(tls_cert.is_some())
        .with_trusted_proxies(args.trusted_proxy.clone())
        .with_session_limits(crate::session::SessionLimits {
            idle_timeout: std::time::Duration::from_secs(args.session_idle_timeout_secs),
            max_age: std::time::Duration::from_secs(args.session_max_age_secs),
            max_sessions: args.max_sessions,
        });
    if !oidc.is_empty() {
        tracing::info!(
            oidc_only = args.oidc_only,
            providers = oidc.len(),
            "SSO (OIDC) is configured"
        );
        for o in oidc {
            state = state.with_oidc(o, args.oidc_only);
        }
        if state.oidc.iter().any(|o| o.has_allow_file()) {
            spawn_allow_reload(state.oidc.clone());
        }
    }
    if let Some(users_file) = &args.users_file {
        let users = crate::users::load(users_file)?;
        tracing::info!(
            users_file = %users_file.display(),
            user_count = users.len(),
            "loaded multi-operator accounts"
        );
        state = state.with_users(users);
    }
    let persistent = args.registries_file.is_some();
    if !persistent {
        tracing::warn!("no --registries-file: registries added in the UI are lost on restart");
    }
    let registries =
        crate::registries::Registries::load(args.registries_file, !args.no_default_registry)?;
    state = state.with_registries(std::sync::Arc::new(registries), persistent);
    let release_watch = crate::release_watch::ReleaseWatch::new(
        env!("CARGO_PKG_VERSION"),
        Some(args.release_feed_url.clone()),
    );
    let _release_task = release_watch.spawn(state.registry_client.clone());
    state = state.with_release_watch(release_watch);
    if let Some(dir) = &args.settings_dir {
        state = state.with_settings_dir(dir.clone());
    }
    if let Some(url) = args.web_sync_url {
        state = state.with_web_sync(url, args.web_sync_token);
    }
    let mut feed_task = None;
    if let Some(aggregator_url) = args.aggregator_url {
        state = state.with_aggregator(aggregator_url.clone(), args.aggregator_token.clone());
        let feed = crate::fleet_feed::FleetFeed::new();
        feed_task = Some(tokio::spawn(crate::fleet_feed::run(
            aggregator_url,
            args.aggregator_token,
            feed.clone(),
        )));
        state = state.with_fleet_feed(feed);
    }
    if let Some(controller_url) = args.controller_url {
        state = state.with_controller(controller_url, args.controller_token);
    }
    if args.session_store == SessionStoreKind::Controller {
        state = state.with_shared_sessions();
    }
    if let Some(proxy_url) = args.proxy_url {
        state = state.with_proxy_admin(proxy_url, args.proxy_token);
    }
    tracing::info!(
        login_required,
        multi_user = state.users.is_some(),
        aggregator_configured = state.aggregator.is_some(),
        controller_configured = state.controller.is_some(),
        "wayhouse-ui starting"
    );

    let mut app = Router::new().route("/healthz", get(|| async { "ok" }));
    if args.metrics_token.is_some() || !login_required {
        app = app.merge(wayhouse_http::metrics::router(
            prometheus,
            wayhouse_http::server::BearerAuth::maybe_rotating(args.metrics_token),
        ));
    } else {
        tracing::info!("/metrics is not served: a login is configured and no --metrics-token");
    }
    let app = crate::origin_guard::with_security_headers(
        app.merge(api::router(state))
            .fallback_service(crate::static_files::service(&args.static_dir)),
    );

    // The console is the one listener browsers reach: prefer the hybrid, but keep browsers working.
    let limits = args.tls.limits().public_facing();
    wayhouse_http::tls::serve(args.listen, app, tls_cert, limits, "wayhouse-ui").await?;

    if let Some(task) = feed_task {
        task.abort();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn args(extra: &[&str]) -> Args {
        let mut v = vec!["wayhouse-ui"];
        v.extend_from_slice(extra);
        Args::try_parse_from(v).unwrap()
    }

    fn providers_file(yaml: &str) -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("providers.yaml");
        std::fs::write(&path, yaml).unwrap();
        let p = path.to_str().unwrap().to_owned();
        (dir, p)
    }

    const TWO: &str = "providers:\n  - {name: corp, issuer: 'https://a.example', client_id: c, role_map: ['admin=g']}\n  - {name: partner, issuer: 'https://b.example', client_id: d, role_map: ['viewer=h']}\n";

    #[test]
    fn provider_settings_on_the_command_line_are_refused_with_a_providers_file() {
        let (_d, f) = providers_file(TWO);
        for flag in [
            ["--oidc-groups-claim", "roles"],
            ["--oidc-scopes", "openid"],
            ["--oidc-display-claim", "email"],
        ] {
            let a = args(&[
                "--oidc-providers-file",
                &f,
                "--oidc-public-url",
                "https://ui.example",
                flag[0],
                flag[1],
            ]);
            assert!(build_oidc(&a, true).is_err(), "{flag:?}");
        }
    }

    #[test]
    fn a_providers_file_builds_one_named_provider_each() {
        let (_d, f) = providers_file(TWO);
        let a = args(&[
            "--oidc-providers-file",
            &f,
            "--oidc-public-url",
            "https://ui.example",
        ]);
        let built = build_oidc(&a, true).unwrap();
        let names: Vec<_> = built.iter().map(|o| o.name().map(str::to_owned)).collect();
        assert_eq!(names, [Some("corp".into()), Some("partner".into())]);
    }

    #[test]
    fn the_two_ways_of_configuring_are_not_mixed() {
        let (_d, f) = providers_file(TWO);
        let both = args(&[
            "--oidc-providers-file",
            &f,
            "--oidc-issuer",
            "https://x.example",
        ]);
        assert!(build_oidc(&both, true).is_err());
        for flag in [
            ["--oidc-client-id", "c"],
            ["--oidc-role-map", "admin=g"],
            ["--oidc-client-secret-file", "/nonexistent"],
            ["--oidc-allow-file", "/nonexistent"],
        ] {
            let a = args(&[
                "--oidc-providers-file",
                &f,
                "--oidc-public-url",
                "https://ui.example",
                flag[0],
                flag[1],
            ]);
            assert!(build_oidc(&a, true).is_err(), "{}", flag[0]);
        }
    }

    #[test]
    fn a_provider_file_needs_the_shared_rules_too() {
        let (_d, f) = providers_file(TWO);
        // No public url.
        assert!(build_oidc(&args(&["--oidc-providers-file", &f]), true).is_err());
        // No local login and no --oidc-only: the provider is named in the message.
        let a = args(&[
            "--oidc-providers-file",
            &f,
            "--oidc-public-url",
            "https://ui.example",
        ]);
        let e = build_oidc(&a, false).err().unwrap().to_string();
        assert!(e.contains("corp"), "{e}");
        // An http issuer is refused per provider.
        let (_d2, bad) = providers_file("providers:\n  - {name: a, issuer: 'http://a.example', client_id: c, role_map: ['admin=g']}\n");
        let a = args(&[
            "--oidc-providers-file",
            &bad,
            "--oidc-public-url",
            "https://ui.example",
        ]);
        assert!(build_oidc(&a, true).is_err());
    }

    #[test]
    fn without_a_source_the_oidc_flags_stand_alone_nowhere() {
        assert!(build_oidc(&args(&[]), true).unwrap().is_empty());
        assert!(build_oidc(&args(&["--oidc-public-url", "https://ui.example"]), true).is_err());
    }
}
