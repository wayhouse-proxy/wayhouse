//! `wayhouse-agent` — the origin-side agent for phase 14 backend transport
//! (`docs/11-backend-transport.md`, `docs/08` "Phase 14" slice 3). Runs on a
//! host behind a game server's network boundary (a home NAT, a different
//! datacenter — anywhere `docs/01`'s "trusted internal network" assumption
//! no longer holds): brings up one local WireGuard interface via
//! `defguard/wireguard-rs` ([`interface`]) and registers its pubkey +
//! fronted backend addresses with `wayhouse-controller`'s backend-peers registry
//! ([`register`], phase 14 slice 2), keyed by a persisted identity
//! ([`keypair`]) so re-registering never changes this origin's pubkey.
//!
//! **Peering with the edge proxy**: `wayhouse`'s side (phase 14 slice 4) only
//! adds *this* agent as a peer once it sees the registration — it never
//! tells this agent about itself. So this agent also subscribes to
//! `wayhouse-controller`'s proxy-peers registry ([`proxy_subscribe`], phase 14
//! slice 7) and reconciles every registered proxy onto this interface, the
//! mirror image of `wayhouse`'s own subscribe-and-reconcile task — a growing
//! proxy fleet, or one added after this origin was deployed, needs no
//! restart here. `--peer-pubkey`/`--peer-endpoint` still exist alongside
//! it as a manual pin (handy for a bootstrap proxy or a deployment too
//! small to bother with the registry) — see [`proxy_subscribe`]'s module
//! doc for why the two don't conflict.

mod address_store;
mod interface;
mod keypair;
mod live_interface;
mod netlink_addr;
mod proxy_subscribe;
mod psk_rotate;
mod register;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use clap::Parser;
use defguard_wireguard_rs::key::Key;
use defguard_wireguard_rs::net::IpAddrMask;
use defguard_wireguard_rs::peer::Peer;
use tracing_subscriber::EnvFilter;

#[derive(Parser, Debug)]
#[command(
    name = "wayhouse-agent",
    version = wayhouse_http::LONG_VERSION,
    about = "Origin-side WireGuard agent for wayhouse's backend transport (phase 14, docs/11)"
)]
struct Args {
    /// Directory holding this agent's persisted WireGuard private key
    /// (created if missing). The key is this origin's stable identity —
    /// never regenerated once it exists.
    #[arg(long, default_value = "wayhouse-agent-data")]
    data_dir: PathBuf,

    /// Base URL of the `wayhouse-controller` backend-peers registry, e.g.
    /// `http://127.0.0.1:9901`.
    #[arg(long)]
    controller_url: Option<String>,

    /// Send bearer tokens over plain `http://` to a non-loopback host. Without it the start is
    /// refused. Only for a network that is private by construction.
    #[arg(long)]
    allow_insecure_controller: bool,

    /// Bearer token for the controller, if `--auth-token` is set there.
    #[arg(long, value_name = "PATH")]
    controller_token_file: Option<std::path::PathBuf>,

    /// Resolved from `--controller-token-file`, `$CREDENTIALS_DIRECTORY/controller-token` or `$WAYHOUSE_CONTROLLER_TOKEN`;
    /// never a command-line value.
    #[arg(skip)]
    controller_token: wayhouse_http::rotating::Token,

    /// This origin's stable identity — what a pool's `backend_sources[].
    /// pubkey`-pinned `tunnel` source (phase 14 slice 5) will look this
    /// origin up by.
    #[arg(long)]
    name: Option<String>,

    /// File holding this origin's tunnel preshared key (base64, 32 bytes). Required: defaults to
    /// `<data-dir>/tunnel-psk` when that exists (written by `enroll`). Set on the controller
    /// side by enrollment; both ends must hold the same key.
    #[arg(long, value_name = "PATH")]
    tunnel_psk_file: Option<PathBuf>,

    /// Local WireGuard interface name.
    #[arg(long, default_value = "wayhouse-agent0")]
    iface: String,

    /// UDP port this interface listens on for the tunnel.
    #[arg(long, default_value_t = 51820)]
    listen_port: u16,

    /// This interface's own tunnel-internal address as `ip/prefix`
    /// (e.g. `10.60.0.2/24`) to **pin** it. Omit to have the controller allocate
    /// one from its `--tunnel-network` (it is returned on registration and
    /// saved to `<data-dir>/tunnel-address`).
    #[arg(long)]
    address: Option<String>,

    /// Backend addresses this origin fronts: `host:port`, or the shorthand
    /// `:port` ("my tunnel address plus this port"). Every host must be this
    /// origin's own tunnel address.
    #[arg(long, value_delimiter = ',')]
    backends: Vec<String>,

    /// This origin's last-known public endpoint to advertise to the
    /// controller — informational only, since WireGuard's own roaming +
    /// keepalive mean it never has to stay correct after the first
    /// handshake (`docs/11` "Locked decisions"). Omit if this origin has no
    /// stable public address at all (e.g. behind a home NAT).
    #[arg(long)]
    endpoint: Option<String>,

    /// How often to re-register with the controller.
    #[arg(long, default_value_t = 30)]
    register_interval_sec: u64,

    /// Skip the kernel WireGuard backend and use boringtun userspace
    /// directly — for hosts with no `CAP_NET_ADMIN` or no `wireguard`
    /// kernel module, where trying the kernel backend first would just be
    /// a guaranteed, logged failure on every run.
    #[arg(long)]
    userspace: bool,

    /// A manually-pinned edge proxy's WireGuard pubkey, in addition to whatever
    /// the proxy-peers registry supplies. Requires `--peer-endpoint` and
    /// `--peer-address`.
    #[arg(long, requires_all = ["peer_endpoint", "peer_address"])]
    peer_pubkey: Option<String>,

    /// The edge proxy's public `ip:port` to dial.
    #[arg(long, requires = "peer_pubkey")]
    peer_endpoint: Option<String>,

    /// The pinned proxy's tunnel address (bare IPv4 or IPv6), routed as a
    /// `/32` or `/128`.
    #[arg(long, requires = "peer_pubkey")]
    peer_address: Option<String>,

    /// PEM file of extra CA certificates to trust for outbound HTTPS, in
    /// addition to the built-in Mozilla roots.
    #[arg(long)]
    ca_file: Option<PathBuf>,
}

/// The controller token, followed while the process runs.
async fn watch_token(file: Option<&Path>) -> anyhow::Result<wayhouse_http::rotating::Token> {
    wayhouse_http::live_secret::watch("controller-token", file, |_| Ok(()))
        .await
        .map_err(anyhow::Error::msg)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let argv: Vec<_> = std::env::args_os().collect();
    if wayhouse_enroll::cli::is_node_cmd(&argv) {
        return wayhouse_enroll::cli::run(wayhouse_enroll::Role::Agent, "wayhouse-agent", argv)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"));
    }
    let mut args = Args::parse_from(argv);
    let enrolled = enrolled_defaults(&args.data_dir)?;
    args.controller_url = args.controller_url.or(enrolled.controller_url);
    args.name = args.name.or(enrolled.name);
    args.tunnel_psk_file = args.tunnel_psk_file.or(enrolled.psk_file);
    let (Some(controller_url), Some(name)) = (args.controller_url.clone(), args.name.clone())
    else {
        anyhow::bail!(
            "--controller-url and --name are required (or run `wayhouse-agent enroll` first)"
        );
    };
    args.controller_token = watch_token(args.controller_token_file.as_deref()).await?;
    // Last resort, after --controller-token-file, the credentials directory and the environment.
    if args.controller_token.is_none() {
        if let Some(p) = &enrolled.token_file {
            args.controller_token = watch_token(Some(p)).await?;
        }
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_env("WAYHOUSE_LOG").unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();
    wayhouse_http::bearer::check_bearer_transport(
        "--controller-url",
        &controller_url,
        args.controller_token.is_some(),
        args.allow_insecure_controller,
    )
    .map_err(anyhow::Error::msg)?;
    if let Some(path) = &args.ca_file {
        let certs = wayhouse_http::init_ca_file(path)?;
        tracing::info!(certs, path = %path.display(), "trusting extra CAs from --ca-file");
    }

    for b in &args.backends {
        let ok = match b.strip_prefix(':') {
            Some(port) => port.parse::<u16>().is_ok(),
            None => b.parse::<SocketAddr>().is_ok(),
        };
        anyhow::ensure!(ok, "--backends entry {b:?} is not host:port or :port");
    }

    // After the flag checks above, so a bad flag is named first.
    let (psk, psk_file) = load_psk(args.tunnel_psk_file.as_deref())?;

    std::fs::create_dir_all(&args.data_dir)
        .with_context(|| format!("creating data dir {:?}", args.data_dir))?;
    let key_path = args.data_dir.join("private.key");
    let private_key = keypair::load_or_generate(&key_path)?;
    let pubkey = private_key.public_key().to_string();
    tracing::info!(pubkey = %pubkey, key_path = %key_path.display(), "wireguard identity ready");

    // The controller is the address authority: register BEFORE the interface
    // exists, because the answer is the interface's address.
    let pinned_cidr = args.address.as_deref();
    if let Some(c) = pinned_cidr {
        address_store::tunnel_ip(address_store::ip_of(c))
            .map_err(|e| anyhow::anyhow!("--address {c:?} must be an ip/prefix: {e}"))?;
    }
    let reg = register::Registration {
        name: name.clone(),
        // The generation this key file holds (0 until a rotation moves it).
        psk_gen: Arc::new(std::sync::atomic::AtomicU64::new(
            wayhouse_enroll::files::read_psk_gen(&psk_file),
        )),
        pubkey: pubkey.clone(),
        endpoint: args.endpoint.clone(),
        backends: args.backends.clone(),
        address: pinned_cidr.map(|c| address_store::ip_of(c).to_string()),
    };
    let client = register::http_client();
    let addr_path = args.data_dir.join("tunnel-address");
    let outcome = register::register_with_retry(
        &client,
        &controller_url,
        wayhouse_http::rotating::signing_of(&args.controller_token).as_deref(),
        &reg,
        Duration::from_secs(30),
    )
    .await;
    let start =
        address_store::resolve_startup(outcome, pinned_cidr, address_store::load(&addr_path))?;
    match start.source {
        address_store::Source::Controller => address_store::save(&addr_path, &start.cidr)?,
        address_store::Source::Saved {
            ref cause,
            ref pin_ignored,
        } => {
            tracing::warn!(
                address = %start.cidr,
                error = %cause,
                "controller unreachable; starting with the last saved tunnel address"
            );
            if let Some(msg) = pin_ignored {
                tracing::warn!("{msg}");
            }
        }
    }
    tracing::info!(address = %start.cidr, "tunnel address ready");
    let address: IpAddrMask = start.cidr.parse().map_err(|e| {
        anyhow::anyhow!(
            "tunnel address {:?} is not a valid ip/cidr: {e}",
            start.cidr
        )
    })?;

    let mut peers = Vec::new();
    if let (Some(peer_pubkey), Some(peer_endpoint), Some(peer_address)) =
        (&args.peer_pubkey, &args.peer_endpoint, &args.peer_address)
    {
        let public_key: Key = peer_pubkey
            .parse()
            .map_err(|e| anyhow::anyhow!("--peer-pubkey {peer_pubkey:?} is not valid: {e}"))?;
        let endpoint: SocketAddr = peer_endpoint
            .parse()
            .with_context(|| format!("--peer-endpoint {peer_endpoint:?} is not a valid ip:port"))?;
        let peer_ip = address_store::tunnel_ip(peer_address)
            .map_err(|e| anyhow::anyhow!("--peer-address: {e}"))?;
        let mut peer = Peer::new(public_key);
        peer.endpoint = Some(endpoint);
        // A host route (`/32` or `/128`) to the pinned proxy's own tunnel
        // address — never 0.0.0.0/0, which would collide with every other
        // proxy's route.
        peer.allowed_ips = vec![IpAddrMask::host(peer_ip)];
        peer.persistent_keepalive_interval = Some(25);
        peer.preshared_key = Some(psk.clone());
        tracing::info!(pubkey = %peer_pubkey, endpoint = %endpoint, "peering with the edge proxy");
        peers.push(peer);
    }

    let wg: Arc<dyn defguard_wireguard_rs::WireguardInterfaceApi + Send + Sync> = Arc::from(
        interface::bring_up_with(
            &args.iface,
            &private_key,
            args.listen_port,
            address.clone(),
            peers,
            args.userspace,
        )
        .context("bringing up the local WireGuard interface")?,
    );
    let live = Arc::new(live_interface::LiveInterface::new(
        wg,
        address,
        netlink_addr::deleter(args.iface.clone()),
        netlink_addr::link_deleter(args.iface.clone()),
        psk,
    ));
    tracing::info!(iface = %args.iface, port = args.listen_port, "wireguard interface up");
    if let Some(ip) = args.peer_address.as_deref().and_then(|a| a.parse().ok()) {
        interface::kick_handshake(ip);
    }

    let reg_for_rotation = reg.clone();
    tokio::spawn(register::run(
        client,
        controller_url.clone(),
        args.controller_token.clone(),
        reg,
        Duration::from_secs(args.register_interval_sec),
        register::AddressSync {
            live: live.clone(),
            pinned_cidr: pinned_cidr.map(str::to_string),
            path: addr_path,
        },
    ));
    let rotate_task = tokio::spawn(
        psk_rotate::Rotation {
            client: register::http_client(),
            controller_url: controller_url.clone(),
            token: args.controller_token.clone(),
            reg: reg_for_rotation,
            psk_file,
            live: live.clone(),
            interval: Duration::from_secs(args.register_interval_sec),
        }
        .run(),
    );
    // Phase 14 slice 7: learn about every edge proxy, not just a manually
    // pinned one — see `proxy_subscribe`'s module doc.
    let subscribe_task = tokio::spawn(proxy_subscribe::run(
        controller_url.clone(),
        args.controller_token.clone(),
        live.clone(),
    ));

    tokio::signal::ctrl_c()
        .await
        .context("waiting for a shutdown signal")?;
    tracing::info!("shutting down, removing the wireguard interface");
    subscribe_task.abort();
    rotate_task.abort();
    if let Err(e) = live.remove() {
        tracing::warn!(error = %e, "failed to remove the wireguard interface cleanly");
    }
    Ok(())
}

/// The origin's tunnel preshared key. There is no keyless tunnel: Curve25519 alone must not
/// protect user traffic, so an agent without a key file refuses to start.
fn load_psk(file: Option<&std::path::Path>) -> anyhow::Result<(Key, PathBuf)> {
    let file = file.ok_or_else(|| {
        anyhow::anyhow!(
            "the tunnel needs a preshared key: run `wayhouse-agent enroll` or pass --tunnel-psk-file"
        )
    })?;
    let key = wayhouse_enroll::files::read_psk(file)?;
    let key = Key::try_from(key.as_str())
        .map_err(|e| anyhow::anyhow!("the tunnel key is not a WireGuard key: {e}"))?;
    Ok((key, file.to_path_buf()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_agent_without_a_tunnel_key_refuses_to_start() {
        let err = load_psk(None).unwrap_err().to_string();
        assert!(err.contains("enroll"), "{err}");
    }

    #[test]
    fn a_key_file_that_is_not_a_wireguard_key_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("tunnel-psk");
        std::fs::write(&file, "not a key").unwrap();
        assert!(load_psk(Some(&file)).is_err());
        let good = wayhouse_enroll::generate_psk();
        wayhouse_enroll::files::replace_psk(&file, &good).unwrap();
        assert!(load_psk(Some(&file)).is_ok());
    }
}

/// What an earlier `enroll` left in the data dir; each field is `None` when it is missing.
#[derive(Default)]
struct Enrolled {
    controller_url: Option<String>,
    name: Option<String>,
    token_file: Option<PathBuf>,
    psk_file: Option<PathBuf>,
}

fn enrolled_defaults(dir: &std::path::Path) -> anyhow::Result<Enrolled> {
    use wayhouse_enroll::files::{read_meta, PSK_FILE, TOKEN_FILE};
    let existing = |name: &str| Some(dir.join(name)).filter(|p| p.is_file());
    if !dir.join(wayhouse_enroll::files::META_FILE).is_file() {
        return Ok(Enrolled {
            psk_file: existing(PSK_FILE),
            ..Enrolled::default()
        });
    }
    let meta = read_meta(dir)?;
    Ok(Enrolled {
        controller_url: Some(meta.controller_url),
        name: Some(meta.name),
        token_file: existing(TOKEN_FILE),
        psk_file: existing(PSK_FILE),
    })
}
