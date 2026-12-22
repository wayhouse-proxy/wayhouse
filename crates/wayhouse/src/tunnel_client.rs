//! `--tunnel-*` — phase 14 slice 4 (`docs/08` "Phase 14", `docs/11-backend-
//! transport.md`): the proxy side of the WireGuard backend transport.
//! Brings up this proxy's own shared WireGuard interface ([`bring_up`] —
//! one shared interface with many peers, `docs/11` "Locked decisions" #2,
//! not one interface per origin) and holds a long-lived `GET
//! /peers/subscribe` connection against `wayhouse-controller`'s backend-peers
//! registry (phase 14 slice 2), reconciling every registered origin onto
//! this interface's peer list (skipping a registration that hasn't changed
//! since the last one applied — see [`run`]'s doc for why that isn't just
//! an optimization).
//!
//! Mirrors `controller_client.rs`'s subscribe/reconnect-with-backoff shape
//! almost exactly — a dropped connection just retries with capped
//! exponential backoff, and the interface itself (like the last-applied
//! `Snapshot`) is left exactly as it was, never torn down, while
//! disconnected (`docs/10` principle 4, "freeze on last-known-good,
//! applied here to WireGuard peers instead of routing config").
//!
//! **Removal**: an origin's deletion arrives as a controller tombstone
//! (`removed`) and removes the matching WireGuard peer; silence alone never
//! does ("last known good"). Each origin is routed as one `/32` (or IPv6 `/128`) host route to
//! its controller-assigned tunnel address. `endpoint` is only ever set when the origin's registration
//! carries one (i.e. this proxy could dial out); the common case — an
//! origin behind a home NAT — leaves the peer endpoint-less, and this
//! proxy passively waits for the origin's own `wayhouse-agent` to initiate the
//! WireGuard handshake (`wayhouse-agent --peer-endpoint/--peer-pubkey`, verified
//! end to end in slice 6 — a static pin, since the proxy already always has
//! a known public address in this design, so there's no discovery problem
//! on that side).

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Duration;

use anyhow::Context;
use defguard_wireguard_rs::key::Key;
use defguard_wireguard_rs::net::IpAddrMask;
use defguard_wireguard_rs::peer::Peer;
use defguard_wireguard_rs::{
    InterfaceConfiguration, Kernel, Userspace, WGApi, WireguardInterfaceApi,
};
use serde::Deserialize;

const RECONNECT_MIN: Duration = Duration::from_millis(500);
const RECONNECT_MAX: Duration = Duration::from_secs(30);
/// How long a stream stays open after a peer failed to configure. The controller
/// emits no event for an unchanged re-registration, so the only way to retry is to
/// reconnect, which replays the whole registry.
const CONFIGURE_RETRY: Duration = Duration::from_secs(30);

#[cfg(unix)]
fn restrict_permissions(path: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("restricting permissions on {}", path.display()))
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &Path) -> anyhow::Result<()> {
    Ok(())
}

/// Tightens an existing key file that is readable by group or others to 0600
/// and says so; a failure only warns, since the key is usable either way.
#[cfg(unix)]
fn tighten_if_loose(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let Ok(meta) = std::fs::metadata(path) else {
        return;
    };
    if meta.permissions().mode() & 0o077 == 0 {
        return;
    }
    match restrict_permissions(path) {
        Ok(()) => {
            tracing::warn!(path = %path.display(), "the WireGuard private key file was readable by others; restricted it to 0600")
        }
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "the WireGuard private key file is readable by others and could not be restricted")
        }
    }
}

#[cfg(not(unix))]
fn tighten_if_loose(_path: &Path) {}

/// Loads this proxy's own WireGuard private key, or generates and persists
/// one on first run — the identical shape `wayhouse-agent::keypair` uses,
/// duplicated rather than shared (there is no `wayhouse-agent` library to depend
/// on; it's a binary crate, same as this one). A stable identity matters
/// less on this side (an origin's peer entry for the proxy is configured
/// statically by whoever runs `wayhouse-agent`, not learned from a registry —
/// see the module doc), but persisting still avoids a pointless key churn
/// on every restart.
pub fn load_or_generate_key(path: &Path) -> anyhow::Result<Key> {
    use std::io::Write;
    if path.exists() {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading private key from {}", path.display()))?;
        let key = Key::try_from(text.trim()).map_err(|e| {
            anyhow::anyhow!(
                "{} does not hold a valid WireGuard key: {e}",
                path.display()
            )
        })?;
        tighten_if_loose(path);
        return Ok(key);
    }

    let key = Key::generate();
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    // Born 0600: a chmod after the write leaves a window in which another local
    // user can open the file, and an fd opened then stays readable.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .with_context(|| format!("creating private key file {}", path.display()))?;
    file.write_all(key.to_string().as_bytes())
        .with_context(|| format!("writing private key to {}", path.display()))?;
    drop(file);
    restrict_permissions(path)?;
    Ok(key)
}

/// The tunnel interface MTU, set explicitly for both backends: the kernel
/// module defaults to 1420, but boringtun's TUN device comes up at 1500
/// (seen in the IPv6-underlay e2e), which leaves no room for WireGuard's
/// 80-byte overhead over an IPv6 underlay. 1420 also stays above IPv6's
/// 1280 minimum.
pub const TUNNEL_MTU: u32 = 1420;

/// Brings up this proxy's shared WireGuard interface — the same
/// kernel-primary, boringtun-fallback shape `wayhouse-agent::interface` uses.
pub fn bring_up(
    ifname: &str,
    private_key: &Key,
    listen_port: u16,
    address: IpAddrMask,
    prefer_userspace: bool,
) -> anyhow::Result<Box<dyn WireguardInterfaceApi + Send + Sync>> {
    let config = InterfaceConfiguration {
        name: ifname.to_string(),
        prvkey: private_key.to_string(),
        addresses: vec![address],
        port: listen_port,
        peers: Vec::new(),
        mtu: Some(TUNNEL_MTU),
        fwmark: None,
    };

    if !prefer_userspace {
        match configure::<Kernel>(ifname, &config) {
            Ok(api) => return Ok(Box::new(api)),
            Err(e) => tracing::warn!(
                error = %e,
                "kernel WireGuard interface unavailable, falling back to boringtun userspace"
            ),
        }
    }
    let api = configure::<Userspace>(ifname, &config)
        .context("bringing up the boringtun userspace WireGuard interface")?;
    Ok(Box::new(api))
}

fn configure<API>(ifname: &str, config: &InterfaceConfiguration) -> anyhow::Result<WGApi<API>>
where
    WGApi<API>: WireguardInterfaceApi + Send + Sync,
{
    let mut api = WGApi::<API>::new(ifname.to_string())
        .with_context(|| format!("creating a WGApi handle for interface {ifname:?}"))?;
    api.create_interface()
        .with_context(|| format!("creating interface {ifname:?}"))?;
    api.configure_interface(config)
        .with_context(|| format!("configuring interface {ifname:?}"))?;
    Ok(api)
}

/// One origin's registration, exactly as `wayhouse-controller::peers::
/// PeerRegistration` serializes it (duplicated wire shape — same precedent
/// `controller_client`'s hand-parsed SSE and `aggregator_client`'s duplicated
/// `IngestPayload` already established).
#[derive(Debug, Clone, Deserialize, PartialEq)]
struct PeerRegistration {
    name: String,
    pubkey: String,
    #[serde(default)]
    endpoint: Option<String>,
    #[serde(default)]
    backends: Vec<String>,
    #[serde(default)]
    tunnel_address: Option<String>,
    /// The sealed secret holding this origin's tunnel preshared key. Without it the peer is not configured.
    #[serde(default, rename = "psk_secret")]
    key_ref: Option<String>,
}

/// Builds the WireGuard peer this registration implies: a **host route to the
/// origin's own tunnel address** (`/32` or `/128`) — the controller guarantees it is
/// unique and that every backend lives on it — and `endpoint` only when the
/// registration carries one (the common-case-absent field, not a bug).
fn to_wg_peer(reg: &PeerRegistration) -> anyhow::Result<Peer> {
    let key = Key::try_from(reg.pubkey.as_str())
        .map_err(|e| anyhow::anyhow!("origin {:?} has an invalid pubkey: {e}", reg.name))?;
    let addr = reg.tunnel_address.as_deref().ok_or_else(|| {
        anyhow::anyhow!(
            "origin {:?} has no tunnel_address (is the controller up to date?)",
            reg.name
        )
    })?;
    let ip: std::net::IpAddr = addr.parse().map_err(|e| {
        anyhow::anyhow!(
            "origin {:?} tunnel_address {addr:?} is invalid: {e}",
            reg.name
        )
    })?;
    let mut peer = Peer::new(key);
    // `/32` for IPv4, `/128` for IPv6.
    peer.set_allowed_ips(vec![IpAddrMask::host(ip)]);
    if let Some(endpoint) = &reg.endpoint {
        peer.set_endpoint(endpoint).map_err(|e| {
            anyhow::anyhow!(
                "origin {:?} endpoint {endpoint:?} is invalid: {e}",
                reg.name
            )
        })?;
    }
    Ok(peer)
}

/// Runs forever, reconnecting with backoff on disconnect — mirrors
/// `controller_client::run`'s shape. Always subscribes from `since=0`: this
/// task holds no persisted local revision cursor across a reconnect, but it
/// does hold `last_applied` (this origin's last-applied registration, by
/// name) across reconnects and across every event on a live connection —
/// found necessary by live end-to-end testing (`docs/08` phase 14 slice 6):
/// [`reconcile_peer`] removes-then-adds the peer (see its doc for why), and
/// `wayhouse-agent` re-registers on a fixed interval regardless of whether
/// anything changed, so without this skip a stable tunnel would never stay
/// up — every re-registration would tear down the handshake the previous
/// one just completed.
pub async fn run(
    controller_url: String,
    token: wayhouse_http::rotating::Token,
    wg: std::sync::Arc<dyn WireguardInterfaceApi + Send + Sync>,
    keyring: Option<wayhouse_secrets::KeyringHandle>,
) {
    let mut backoff = RECONNECT_MIN;
    let mut last_applied: HashMap<String, PeerRegistration> = HashMap::new();
    // Skipped reused keys already reported, across reconnects.
    let mut warned: HashSet<(String, String)> = HashSet::new();
    loop {
        match subscribe_once(
            &controller_url,
            &token,
            wg.as_ref(),
            keyring.as_ref(),
            &mut last_applied,
            &mut warned,
        )
        .await
        {
            Ok(()) => {
                backoff = RECONNECT_MIN;
                tracing::warn!(
                    controller = %controller_url,
                    "backend-peers subscribe stream ended; reconnecting"
                );
            }
            Err(e) => {
                tracing::warn!(
                    error = %e, controller = %controller_url,
                    "backend-peers subscribe connection failed; keeping the current \
                     WireGuard peer set and retrying"
                );
            }
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(RECONNECT_MAX);
    }
}

async fn subscribe_once(
    base_url: &str,
    token: &wayhouse_http::rotating::Token,
    wg: &(dyn WireguardInterfaceApi + Send + Sync),
    keyring: Option<&wayhouse_secrets::KeyringHandle>,
    last_applied: &mut HashMap<String, PeerRegistration>,
    warned: &mut HashSet<(String, String)>,
) -> anyhow::Result<()> {
    let url = format!("{base_url}/peers/subscribe");
    let mut req = wayhouse_http::client().get(&url);
    if let Some(token) = wayhouse_http::rotating::signing_of(token) {
        req = req.bearer_auth(token);
    }
    let mut resp = req
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("connecting to {url}: {}", wayhouse_http::error_chain(&e)))?;
    if !resp.status().is_success() {
        anyhow::bail!("controller {url} returned {}", resp.status());
    }
    tracing::info!(controller = %base_url, "subscribed to backend-peers updates");

    let mut buf = wayhouse_http::sse::EventBuffer::new();
    let mut retry_at: Option<tokio::time::Instant> = None;
    // After a failed key fetch the controller's secret store is not asked again until the
    // reconnect, so one hung or refusing controller costs one timeout, not one per event.
    let mut fetch_failed: Option<String> = None;
    loop {
        let read = match retry_at {
            Some(at) => match tokio::time::timeout_at(at, resp.chunk()).await {
                Ok(read) => read,
                Err(_) => {
                    tracing::warn!(
                        "a WireGuard peer failed to configure; reconnecting to retry it"
                    );
                    return Ok(());
                }
            },
            None => {
                match tokio::time::timeout(wayhouse_http::sse::IDLE_TIMEOUT, resp.chunk()).await {
                    Ok(read) => read,
                    Err(_) => anyhow::bail!(
                        "subscribe stream from {base_url} sent nothing for {:?}; reconnecting",
                        wayhouse_http::sse::IDLE_TIMEOUT
                    ),
                }
            }
        };
        let chunk = read.map_err(|e| {
            anyhow::anyhow!(
                "reading subscribe stream from {base_url}: {}",
                wayhouse_http::error_chain(&e)
            )
        })?;
        let Some(bytes) = chunk else {
            return Ok(()); // server closed the stream
        };
        buf.push(&bytes)
            .map_err(|e| anyhow::anyhow!("subscribe stream from {base_url}: {e}"))?;

        while let Some(event) = buf.next_event() {
            if let Some(ev) = parse_sse_event(&event) {
                // Only a registration that will be applied needs its key: an unchanged one is
                // skipped, so a catch-up of N origins is not N sequential fetches.
                let psk = match &ev {
                    Event::Registered(reg) if !matches!(plan(last_applied, &ev), Action::Skip) => {
                        Some(psk_for(base_url, token, keyring, reg, &mut fetch_failed).await)
                    }
                    _ => None,
                };
                if apply_event(wg, last_applied, warned, &ev, psk) {
                    retry_at.get_or_insert(tokio::time::Instant::now() + CONFIGURE_RETRY);
                }
            }
        }
    }
}

/// The preshared key this registration's origin holds: an error when it names no secret or one
/// this proxy cannot open (the peer must not come up without its key).
async fn psk_for(
    base_url: &str,
    token: &wayhouse_http::rotating::Token,
    keyring: Option<&wayhouse_secrets::KeyringHandle>,
    reg: &PeerRegistration,
    fetch_failed: &mut Option<String>,
) -> Result<Key, String> {
    let Some(name) = &reg.key_ref else {
        return Err(NO_KEY.into());
    };
    if let Some(why) = fetch_failed {
        return Err(why.clone());
    }
    // Taken per key: the stream it serves may have opened several tokens ago.
    let signing = wayhouse_http::rotating::signing_of(token);
    let fetched = crate::secrets::fetch_sealed_classified(base_url, signing.as_deref(), name)
        .await
        .map_err(|(e, outage)| {
            let why = e.to_string();
            // Only an outage stops later fetches on this stream; a problem with this one
            // origin's secret must not hold back the other origins.
            if outage {
                *fetch_failed = Some(why.clone());
            }
            why
        })?;
    open_psk(
        reg,
        keyring
            .map(wayhouse_secrets::KeyringHandle::current)
            .as_deref(),
        fetched,
    )
}

const NO_KEY: &str =
    "it registered without a tunnel key (a tunnel peer needs a preshared key; enroll it again)";

fn open_psk(
    reg: &PeerRegistration,
    keyring: Option<&wayhouse_secrets::Keyring>,
    fetched: crate::secrets::Fetched,
) -> Result<Key, String> {
    let Some(name) = &reg.key_ref else {
        return Err(NO_KEY.into());
    };
    // Only the key enrollment made for this very origin; never another origin's or a cluster secret.
    if wayhouse_enroll::psk_secret_gen(&reg.name, name).is_none() {
        return Err("it names a tunnel key that is not its own".into());
    }
    let Some(keyring) = keyring else {
        return Err("its tunnel key needs this proxy's secret key (--secret-key-file)".into());
    };
    let crate::secrets::Fetched::Sealed(sealed) = fetched else {
        return Err("its tunnel key is not stored on the controller".into());
    };
    let value = crate::secrets::floor()
        .open_cluster(keyring, name, &sealed)
        .map_err(|e| match e {
            wayhouse_secrets::FloorError::Open(_) => {
                "its tunnel key does not open with this proxy's secret key".to_string()
            }
            other => format!("its tunnel key: {other}"),
        })?;
    let text = std::str::from_utf8(value.expose())
        .map_err(|_| "its tunnel key is malformed".to_string())?;
    Key::try_from(text).map_err(|_| "its tunnel key is malformed".into())
}

/// Applies one event to the WireGuard device and records what it applied. `true`
/// when a peer failed to configure and wants a retry.
fn apply_event(
    wg: &(dyn WireguardInterfaceApi + Send + Sync),
    last_applied: &mut HashMap<String, PeerRegistration>,
    warned: &mut HashSet<(String, String)>,
    ev: &Event,
    psk: Option<Result<Key, String>>,
) -> bool {
    let mut retry = false;
    match plan(last_applied, ev) {
        Action::Skip => {
            if let Event::Registered(reg) = ev {
                if let Some(holder) = reused_key_holder(last_applied, reg, warned) {
                    tracing::warn!(
                        name = %reg.name,
                        held_by = %holder,
                        "skipping a tunnel registration: its public key is already registered \
                         under another name; give each proxy and agent its own key"
                    );
                }
            }
        }
        Action::Reconcile(reg) => {
            // Never configure the peer without the key its origin holds: that would silently
            // drop the PSK protection. An origin that rotated its public key is cut off at once
            // (the old key must stop working); any other change keeps the installed peer and its
            // record, so a later removal still finds it, and the retry reconciles it again.
            let psk = match psk.unwrap_or_else(|| Err("its tunnel key was not fetched".into())) {
                Ok(k) => k,
                Err(why) => {
                    tracing::warn!(origin = %reg.name, "not configuring the peer: {why}");
                    if let Some(old) = replaced_pubkey(last_applied, reg) {
                        remove_peer(wg, &reg.name, old);
                        last_applied.remove(&reg.name);
                    }
                    return true;
                }
            };
            let replaced = replaced_pubkey(last_applied, reg).is_some();
            if let Some(old) = replaced_pubkey(last_applied, reg) {
                remove_peer(wg, &reg.name, old);
            }
            // Recorded only once the peer is configured: an identical
            // registration is skipped by `plan`, so one recorded after a failed
            // configure would never be retried.
            match reconcile_peer(wg, reg, psk) {
                Reconciled::Configured => {
                    last_applied.insert(reg.name.clone(), reg.clone());
                }
                Reconciled::ConfigureFailed => {
                    last_applied.remove(&reg.name);
                    retry = true;
                }
                // The device is untouched for an unchanged key, so the installed
                // peer keeps its record and a later removal still finds it. A
                // replaced key's peer is already gone with its record.
                Reconciled::Malformed => {
                    if replaced {
                        last_applied.remove(&reg.name);
                    }
                }
            }
        }
        Action::Remove(pubkey) => {
            if let Event::Removed(name) = ev {
                remove_peer(wg, name, &pubkey);
                last_applied.remove(name);
            }
        }
    }
    retry
}

#[derive(Debug, PartialEq)]
enum Event {
    Registered(PeerRegistration),
    Removed(String),
}

/// Parses one SSE event block — identical shape to
/// `wayhouse-agent::proxy_subscribe::parse_sse_event`.
fn parse_sse_event(event: &str) -> Option<Event> {
    let data_line = event
        .split('\n')
        .find_map(|line| line.strip_prefix("data:"))?
        .trim_start();
    let payload: serde_json::Value = serde_json::from_str(data_line).ok()?;
    if let Some(name) = payload
        .get("removed")
        .and_then(|r| r.get("name"))
        .and_then(|n| n.as_str())
    {
        return Some(Event::Removed(name.to_string()));
    }
    serde_json::from_value(payload.get("registration")?.clone())
        .ok()
        .map(Event::Registered)
}

#[derive(Debug, PartialEq)]
enum Action<'a> {
    Skip,
    Reconcile(&'a PeerRegistration),
    /// Remove the WireGuard peer with this pubkey.
    Remove(String),
}

/// What to do with `event` given what is already applied — pure, so the
/// catch-up replay (add, then removal) is testable without a WireGuard device.
fn plan<'a>(applied: &HashMap<String, PeerRegistration>, event: &'a Event) -> Action<'a> {
    match event {
        Event::Registered(reg) if applied.get(&reg.name) == Some(reg) => Action::Skip,
        // The controller refuses a pubkey held under another name; a stream that carries
        // one anyway must not make this registration replace or remove that peer.
        Event::Registered(reg) if pubkey_held_by_another(applied, reg) => Action::Skip,
        Event::Registered(reg) => Action::Reconcile(reg),
        Event::Removed(name) => match applied.get(name) {
            Some(old) => Action::Remove(old.pubkey.clone()),
            None => Action::Skip,
        },
    }
}

/// The name that already holds `reg`'s public key, the first time this name and key are
/// seen (recorded in `warned`), for a log line: `plan` skips such a registration, and
/// without a line an operator sees a registered peer that never connects (#340).
fn reused_key_holder(
    applied: &HashMap<String, PeerRegistration>,
    reg: &PeerRegistration,
    warned: &mut HashSet<(String, String)>,
) -> Option<String> {
    let holder = applied
        .iter()
        .find(|(name, other)| **name != reg.name && other.pubkey == reg.pubkey)
        .map(|(name, _)| name.clone())?;
    warned
        .insert((reg.name.clone(), reg.pubkey.clone()))
        .then_some(holder)
}

fn pubkey_held_by_another(
    applied: &HashMap<String, PeerRegistration>,
    reg: &PeerRegistration,
) -> bool {
    applied
        .iter()
        .any(|(name, other)| *name != reg.name && other.pubkey == reg.pubkey)
}

/// The pubkey of a peer that `reg` supersedes: the same name now registered
/// under a different key. `reconcile_peer` only touches the new key's peer, so
/// without removing this one the old key would stay a live peer (with its
/// routes) until the interface is torn down.
fn replaced_pubkey<'a>(
    applied: &'a HashMap<String, PeerRegistration>,
    reg: &PeerRegistration,
) -> Option<&'a str> {
    applied
        .get(&reg.name)
        .map(|old| old.pubkey.as_str())
        .filter(|old| *old != reg.pubkey)
}

fn remove_peer(wg: &(dyn WireguardInterfaceApi + Send + Sync), name: &str, pubkey: &str) {
    match Key::try_from(pubkey) {
        Ok(key) => match wg.remove_peer(&key) {
            Ok(()) => tracing::info!(origin = %name, "removed wireguard peer for a deleted origin"),
            Err(e) => tracing::warn!(origin = %name, error = %e, "failed to remove wireguard peer"),
        },
        Err(e) => {
            tracing::error!(origin = %name, error = %e, "cannot remove a peer with an invalid pubkey")
        }
    }
}

/// What `reconcile_peer` did to the device.
enum Reconciled {
    Configured,
    /// The old peer was removed and the new one could not be added.
    ConfigureFailed,
    /// The registration could not be turned into a peer; the device is untouched.
    Malformed,
}

/// Removes any existing peer under this pubkey before adding it back with
/// the latest fields — found by live end-to-end testing (`docs/08` phase 14
/// slice 6) to be required, not just defensive: `defguard_boringtun`'s
/// userspace backend panics ("Modifying existing peers is not yet
/// supported") if `configure_peer` is called for a pubkey it already has,
/// unlike the kernel backend's netlink upsert. `remove_peer` on a pubkey
/// that isn't configured yet is a harmless no-op on both backends, so this
/// is safe to do unconditionally on every registration, including the
/// first one for a given origin.
///
/// Returns what happened to the device.
fn reconcile_peer(
    wg: &(dyn WireguardInterfaceApi + Send + Sync),
    reg: &PeerRegistration,
    psk: Key,
) -> Reconciled {
    match to_wg_peer(reg) {
        Ok(mut peer) => {
            peer.preshared_key = Some(psk);
            if let Err(e) = wg.remove_peer(&peer.public_key) {
                tracing::debug!(
                    origin = %reg.name, error = %e,
                    "removing any existing wireguard peer before reconfiguring it \
                     (harmless if it wasn't configured yet)"
                );
            }
            match wg.configure_peer(&peer) {
                Ok(()) => {
                    tracing::info!(
                        origin = %reg.name,
                        address = ?reg.tunnel_address,
                        backends = ?reg.backends,
                        has_endpoint = reg.endpoint.is_some(),
                        "reconciled wireguard peer for origin"
                    );
                    Reconciled::Configured
                }
                Err(e) => {
                    tracing::error!(
                        origin = %reg.name, error = %e,
                        "failed to configure wireguard peer for origin"
                    );
                    Reconciled::ConfigureFailed
                }
            }
        }
        Err(e) => {
            tracing::error!(
                origin = %reg.name, error = %e,
                "skipping a malformed peer registration"
            );
            Reconciled::Malformed
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A failed configure must not be recorded as applied: `plan` skips an
    /// identical registration, so the peer would stay missing until its
    /// content changed or the process restarted (#311).
    #[test]
    fn a_peer_whose_configure_failed_is_retried_by_the_next_identical_event() {
        use crate::live_interface::testing::Fake;
        let wg = Fake {
            log: std::sync::Arc::default(),
            fail_assign: vec![],
            fail_remove: false,
            fail_configure: std::sync::Mutex::new(1),
        };
        let reg = PeerRegistration {
            name: "home".into(),
            pubkey: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into(),
            endpoint: None,
            backends: vec![],
            tunnel_address: Some("10.60.0.2".into()),
            key_ref: None,
        };
        let ev = Event::Registered(reg.clone());
        let mut applied = HashMap::new();

        assert!(
            apply_event(
                &wg,
                &mut applied,
                &mut HashSet::new(),
                &ev,
                Some(Ok(Key::new([3; 32])))
            ),
            "a failed configure asks for a retry"
        );
        assert!(applied.is_empty(), "a failed configure is not applied");
        assert_eq!(plan(&applied, &ev), Action::Reconcile(&reg));

        assert!(!apply_event(
            &wg,
            &mut applied,
            &mut HashSet::new(),
            &ev,
            Some(Ok(Key::new([3; 32])))
        ));
        assert_eq!(applied.get("home"), Some(&reg));
    }

    /// The stream may have opened several tokens ago, so each key is fetched with the newest one.
    #[tokio::test]
    async fn a_key_is_fetched_with_the_token_of_that_moment_not_the_streams() {
        use std::sync::{Arc, Mutex};
        use std::time::Duration;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let token = wayhouse_http::rotating::fixed("first-token-0123456789");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (log, rotate) = (seen.clone(), token.clone().unwrap());
        tokio::spawn(async move {
            let mut stream = None;
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut head = [0; 4096];
                let n = socket.read(&mut head).await.unwrap();
                let head = String::from_utf8_lossy(&head[..n]).to_lowercase();
                let bearer = head.lines().find_map(|l| l.strip_prefix("authorization: "));
                log.lock()
                    .unwrap()
                    .push(bearer.unwrap_or("none").to_owned());
                if stream.is_none() {
                    // The stream is open; the token changes, then a registration arrives.
                    rotate.rotate("second-token-0123456789", Duration::ZERO, Duration::ZERO);
                    let name = wayhouse_enroll::psk_secret_name_gen("home", 1);
                    let event = format!(
                        "data: {{\"registration\":{{\"name\":\"home\",\"pubkey\":\"{RING}\",\
                         \"backends\":[],\"psk_secret\":\"{name}\"}}}}\n\n"
                    );
                    let answer = format!("HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n{event}");
                    socket.write_all(answer.as_bytes()).await.unwrap();
                    stream = Some(socket);
                } else {
                    let answer = "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n";
                    socket.write_all(answer.as_bytes()).await.unwrap();
                    // End the stream, so that the subscription returns.
                    stream = None;
                    break;
                }
            }
            drop(stream);
        });
        let wg = crate::live_interface::testing::Fake {
            log: Arc::default(),
            fail_assign: vec![],
            fail_remove: false,
            fail_configure: Mutex::new(0),
        };
        let mut applied = HashMap::new();
        let mut warned = HashSet::new();
        let done = subscribe_once(&url, &token, &wg, None, &mut applied, &mut warned);
        let _ = tokio::time::timeout(Duration::from_secs(10), done)
            .await
            .expect("the stream ends");
        assert_eq!(
            *seen.lock().unwrap(),
            [
                "bearer first-token-0123456789",
                "bearer second-token-0123456789"
            ]
        );
    }

    fn origin(name: &str, key_ref: Option<String>) -> PeerRegistration {
        PeerRegistration {
            name: name.into(),
            pubkey: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into(),
            endpoint: None,
            backends: vec![],
            tunnel_address: Some("10.60.0.2".into()),
            key_ref,
        }
    }

    const RING: &str = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";

    fn sealed_psk(origin: &str, psk: &str) -> crate::secrets::Fetched {
        let ring = wayhouse_secrets::Keyring::parse(RING).unwrap();
        crate::secrets::Fetched::Sealed(
            ring.seal_cluster_rev(
                &wayhouse_enroll::psk_secret_name(origin),
                psk.as_bytes(),
                wayhouse_secrets::unix_now(),
            )
            .unwrap(),
        )
    }

    #[test]
    fn a_registered_origins_sealed_psk_opens_into_the_peers_preshared_key() {
        let psk = &*wayhouse_enroll::generate_psk();
        let reg = origin("home", Some(wayhouse_enroll::psk_secret_name("home")));
        let ring = wayhouse_secrets::Keyring::parse(RING).unwrap();
        let key = open_psk(&reg, Some(&ring), sealed_psk("home", psk)).unwrap();
        assert_eq!(
            key.to_string(),
            Key::try_from(psk.as_str()).unwrap().to_string()
        );
        let err = open_psk(&origin("home", None), None, crate::secrets::Fetched::Absent);
        assert!(
            err.unwrap_err().contains("without a tunnel key"),
            "a registration naming no key never gets an unkeyed peer"
        );
    }

    #[test]
    fn a_psk_that_cannot_be_used_is_an_error_not_a_silent_downgrade() {
        let psk = &*wayhouse_enroll::generate_psk();
        let own = Some(wayhouse_enroll::psk_secret_name("home"));
        let ring = wayhouse_secrets::Keyring::parse(RING).unwrap();
        let other =
            wayhouse_secrets::Keyring::parse("AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=")
                .unwrap();
        // No key file, key not stored, wrong key, another origin's secret, a non-key value.
        assert!(open_psk(&origin("home", own.clone()), None, sealed_psk("home", psk)).is_err());
        assert!(open_psk(
            &origin("home", own.clone()),
            Some(&ring),
            crate::secrets::Fetched::Absent
        )
        .is_err());
        assert!(open_psk(
            &origin("home", own.clone()),
            Some(&other),
            sealed_psk("home", psk)
        )
        .is_err());
        let theirs = Some(wayhouse_enroll::psk_secret_name("other"));
        assert!(open_psk(
            &origin("home", theirs),
            Some(&ring),
            sealed_psk("other", psk)
        )
        .is_err());
        assert!(open_psk(
            &origin("home", own),
            Some(&ring),
            sealed_psk("home", "not a key")
        )
        .is_err());
    }

    #[test]
    fn a_peer_whose_psk_cannot_be_opened_is_left_unconfigured_and_retried() {
        use crate::live_interface::testing::Fake;
        let wg = Fake {
            log: std::sync::Arc::default(),
            fail_assign: vec![],
            fail_remove: false,
            fail_configure: std::sync::Mutex::new(0),
        };
        let ev = Event::Registered(origin(
            "home",
            Some(wayhouse_enroll::psk_secret_name("home")),
        ));
        let mut applied = HashMap::new();
        assert!(apply_event(
            &wg,
            &mut applied,
            &mut HashSet::new(),
            &ev,
            Some(Err("no key".into()))
        ));
        assert!(applied.is_empty());
        assert!(
            wg.log.lock().unwrap().is_empty(),
            "nothing reached the device"
        );
    }

    #[test]
    fn a_registration_to_apply_with_no_key_fetched_is_left_unconfigured_and_retried() {
        let wg = fake_wg();
        let ev = Event::Registered(origin(
            "home",
            Some(wayhouse_enroll::psk_secret_name("home")),
        ));
        let mut applied = HashMap::new();
        assert!(apply_event(
            &wg,
            &mut applied,
            &mut HashSet::new(),
            &ev,
            None
        ));
        assert!(applied.is_empty());
        assert!(wg.log.lock().unwrap().is_empty(), "no peer without a key");
    }

    fn fake_wg() -> crate::live_interface::testing::Fake {
        crate::live_interface::testing::Fake {
            log: std::sync::Arc::default(),
            fail_assign: vec![],
            fail_remove: false,
            fail_configure: std::sync::Mutex::new(0),
        }
    }

    #[test]
    fn a_failed_key_fetch_keeps_the_installed_peer_when_only_other_fields_changed() {
        let wg = fake_wg();
        let reg = origin("home", None);
        let mut applied = HashMap::new();
        apply_event(
            &wg,
            &mut applied,
            &mut HashSet::new(),
            &Event::Registered(reg.clone()),
            Some(Ok(Key::new([3; 32]))),
        );
        let installed = wg.log.lock().unwrap().len();
        let mut changed = reg.clone();
        changed.tunnel_address = Some("10.60.0.9".into());
        assert!(apply_event(
            &wg,
            &mut applied,
            &mut HashSet::new(),
            &Event::Registered(changed),
            Some(Err("controller down".into())),
        ));
        assert_eq!(applied.get("home"), Some(&reg), "the record stays");
        assert_eq!(wg.log.lock().unwrap().len(), installed, "device untouched");
        // A later removal still finds the peer.
        apply_event(
            &wg,
            &mut applied,
            &mut HashSet::new(),
            &Event::Removed("home".into()),
            Some(Ok(Key::new([3; 32]))),
        );
        assert!(applied.is_empty());
        assert!(
            wg.log.lock().unwrap().len() > installed,
            "the peer was removed"
        );
    }

    #[test]
    fn a_failed_key_fetch_for_a_rotated_public_key_cuts_the_old_peer_off() {
        let wg = fake_wg();
        let reg = origin("home", None);
        let mut applied = HashMap::new();
        apply_event(
            &wg,
            &mut applied,
            &mut HashSet::new(),
            &Event::Registered(reg.clone()),
            Some(Ok(Key::new([3; 32]))),
        );
        let installed = wg.log.lock().unwrap().len();
        let mut rotated = reg.clone();
        rotated.pubkey = "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB=".into();
        assert!(apply_event(
            &wg,
            &mut applied,
            &mut HashSet::new(),
            &Event::Registered(rotated),
            Some(Err("controller down".into())),
        ));
        assert!(applied.is_empty(), "no record of a peer that is gone");
        assert!(
            wg.log.lock().unwrap().len() > installed,
            "the old key's peer was removed"
        );
    }

    /// A malformed update leaves the device alone, so the installed peer keeps
    /// its record and a later removal still finds it.
    #[test]
    fn a_malformed_update_keeps_the_installed_peers_record() {
        use crate::live_interface::testing::Fake;
        let wg = Fake {
            log: std::sync::Arc::default(),
            fail_assign: vec![],
            fail_remove: false,
            fail_configure: std::sync::Mutex::new(0),
        };
        let reg = PeerRegistration {
            name: "home".into(),
            pubkey: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into(),
            endpoint: None,
            backends: vec![],
            tunnel_address: Some("10.60.0.2".into()),
            key_ref: None,
        };
        let mut applied = HashMap::new();
        apply_event(
            &wg,
            &mut applied,
            &mut HashSet::new(),
            &Event::Registered(reg.clone()),
            Some(Ok(Key::new([3; 32]))),
        );
        let mut broken = reg.clone();
        broken.tunnel_address = Some("not-an-address".into());

        apply_event(
            &wg,
            &mut applied,
            &mut HashSet::new(),
            &Event::Registered(broken),
            Some(Ok(Key::new([3; 32]))),
        );
        assert_eq!(applied.get("home"), Some(&reg));
        apply_event(
            &wg,
            &mut applied,
            &mut HashSet::new(),
            &Event::Removed("home".into()),
            Some(Ok(Key::new([3; 32]))),
        );
        assert!(applied.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_loose_existing_key_file_is_tightened_on_load() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("private.key");
        let key = load_or_generate_key(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let again = load_or_generate_key(&path).unwrap();
        assert_eq!(again.to_string(), key.to_string());
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "mode is {mode:o}");
    }

    #[test]
    fn parses_a_well_formed_data_event() {
        let event = r#"data: {"revision":1,"registration":{"name":"home","pubkey":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=","endpoint":"203.0.113.7:51820","backends":["10.60.0.2:1"]}}"#;
        let Some(Event::Registered(reg)) = parse_sse_event(event) else {
            panic!("expected a registration event");
        };
        assert_eq!(reg.name, "home");
        assert_eq!(reg.endpoint.as_deref(), Some("203.0.113.7:51820"));
        assert_eq!(reg.backends, vec!["10.60.0.2:1"]);
    }

    #[test]
    fn a_keep_alive_comment_block_is_not_a_data_event() {
        assert!(parse_sse_event(": keep-alive").is_none());
    }

    #[test]
    fn malformed_json_is_ignored_not_a_panic() {
        assert!(parse_sse_event("data: not json").is_none());
    }

    #[test]
    fn a_registration_missing_a_required_field_is_ignored() {
        assert!(parse_sse_event(r#"data: {"revision":1,"registration":{"pubkey":"x"}}"#).is_none());
    }

    #[test]
    fn to_wg_peer_rejects_a_malformed_pubkey() {
        let reg = PeerRegistration {
            name: "home".into(),
            pubkey: "not-a-key".into(),
            endpoint: None,
            backends: vec![],
            tunnel_address: None,
            key_ref: None,
        };
        assert!(to_wg_peer(&reg).is_err());
    }

    #[test]
    fn to_wg_peer_leaves_endpoint_unset_when_the_registration_has_none() {
        let reg = PeerRegistration {
            name: "home".into(),
            pubkey: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into(),
            endpoint: None,
            backends: vec![],
            tunnel_address: Some("10.60.0.5".into()),
            key_ref: None,
        };
        let peer = to_wg_peer(&reg).unwrap();
        assert!(peer.endpoint.is_none());
    }

    fn reg(addr: Option<&str>) -> PeerRegistration {
        PeerRegistration {
            name: "home".into(),
            pubkey: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into(),
            endpoint: None,
            backends: vec![],
            tunnel_address: addr.map(str::to_string),
            key_ref: None,
        }
    }

    #[test]
    fn to_wg_peer_routes_the_origins_tunnel_address_as_a_host_route() {
        // Even with no backends yet the origin is reachable at its address.
        let peer = to_wg_peer(&reg(Some("10.60.0.5"))).unwrap();
        assert_eq!(peer.allowed_ips.len(), 1);
        assert_eq!(peer.allowed_ips[0].cidr, 32);
        assert_eq!(peer.allowed_ips[0].address.to_string(), "10.60.0.5");
    }

    #[test]
    fn an_ipv6_origin_is_routed_as_a_slash_128() {
        let peer = to_wg_peer(&reg(Some("fd49::2"))).unwrap();
        assert_eq!(peer.allowed_ips.len(), 1);
        assert_eq!(peer.allowed_ips[0].cidr, 128);
        assert_eq!(peer.allowed_ips[0].address.to_string(), "fd49::2");
    }

    #[test]
    fn an_ipv6_origin_endpoint_is_accepted() {
        let mut r = reg(Some("fd49::2"));
        r.endpoint = Some("[2001:db8::7]:51820".into());
        assert_eq!(
            to_wg_peer(&r).unwrap().endpoint,
            Some("[2001:db8::7]:51820".parse().unwrap())
        );
    }

    #[test]
    fn to_wg_peer_rejects_an_origin_without_a_tunnel_address() {
        assert!(to_wg_peer(&reg(None)).is_err());
    }

    #[test]
    fn parses_a_registration_and_a_tombstone_event() {
        let event = r#"data: {"revision":1,"registration":{"name":"home","pubkey":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=","endpoint":"203.0.113.7:51820","backends":["10.60.0.2:1"],"tunnel_address":"10.60.0.2"}}"#;
        assert!(matches!(parse_sse_event(event), Some(Event::Registered(_))));
        let gone = r#"data: {"revision":2,"removed":{"name":"home"}}"#;
        assert_eq!(parse_sse_event(gone), Some(Event::Removed("home".into())));
    }

    #[test]
    fn plan_skips_unchanged_reconciles_changed_and_removes_known() {
        let mut applied = HashMap::new();
        let r = reg(Some("10.60.0.5"));
        assert_eq!(
            plan(&applied, &Event::Registered(r.clone())),
            Action::Reconcile(&r)
        );
        applied.insert(r.name.clone(), r.clone());
        assert_eq!(plan(&applied, &Event::Registered(r.clone())), Action::Skip);
        assert_eq!(
            plan(&applied, &Event::Removed("home".into())),
            Action::Remove(r.pubkey.clone())
        );
        assert_eq!(
            plan(&applied, &Event::Removed("other".into())),
            Action::Skip
        );
    }

    #[test]
    fn a_skipped_reused_key_is_reported_once_per_name_and_key() {
        let mut applied = HashMap::new();
        let first = reg(Some("10.60.0.5"));
        applied.insert(first.name.clone(), first.clone());
        let mut dup = reg(Some("10.60.0.6"));
        dup.name = "other".into();
        let mut warned = HashSet::new();
        assert_eq!(
            reused_key_holder(&applied, &dup, &mut warned),
            Some(first.name.clone())
        );
        assert_eq!(reused_key_holder(&applied, &dup, &mut warned), None);
        // The same name presenting a different reused key is a new report.
        let mut other_key = first.clone();
        other_key.name = "third".into();
        assert_eq!(
            reused_key_holder(&applied, &other_key, &mut warned),
            Some(first.name.clone())
        );
        // Nothing to report for an unshared key.
        dup.pubkey = "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB=".into();
        assert_eq!(reused_key_holder(&applied, &dup, &mut warned), None);
    }

    #[test]
    fn a_registration_reusing_another_names_pubkey_is_skipped() {
        let mut applied = HashMap::new();
        let first = reg(Some("10.60.0.5"));
        applied.insert(first.name.clone(), first.clone());
        let mut dup = reg(Some("10.60.0.6"));
        dup.name = "other".into();
        assert_eq!(dup.pubkey, first.pubkey);
        assert_eq!(
            plan(&applied, &Event::Registered(dup.clone())),
            Action::Skip
        );
        dup.pubkey = "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB=".into();
        assert_eq!(
            plan(&applied, &Event::Registered(dup.clone())),
            Action::Reconcile(&dup)
        );
    }

    #[test]
    fn registered_then_removed_leaves_nothing() {
        // A catch-up from revision 0 replays the add and then the removal;
        // applying both in order must end with no peer tracked.
        let mut applied = HashMap::new();
        let r = reg(Some("10.60.0.5"));
        let add = Event::Registered(r.clone());
        match plan(&applied, &add) {
            Action::Reconcile(reg) => {
                applied.insert(reg.name.clone(), reg.clone());
            }
            other => panic!("expected Reconcile, got {other:?}"),
        }
        assert_eq!(applied.len(), 1);
        let del = Event::Removed("home".into());
        assert_eq!(plan(&applied, &del), Action::Remove(r.pubkey.clone()));
        applied.remove("home");
        assert!(applied.is_empty());
    }
    #[test]
    fn a_name_re_registered_under_a_new_key_replaces_the_old_keys_peer() {
        let mut applied = HashMap::new();
        let old = reg(Some("10.60.0.3"));
        assert_eq!(replaced_pubkey(&applied, &old), None, "first sight");
        applied.insert(old.name.clone(), old.clone());
        assert_eq!(replaced_pubkey(&applied, &old), None, "same key");
        let mut new = old.clone();
        new.pubkey = "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB=".into();
        assert_eq!(replaced_pubkey(&applied, &new), Some(old.pubkey.as_str()));
    }
}
