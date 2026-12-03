//! `--ha-peers` addressing: how a replica names its peers and how every
//! replica-to-replica URL (Raft RPCs, forwarded writes) is built from that.
//!
//! An entry is `id=host:port` (plain HTTP, the original form) or
//! `id=https://host[:port]` / `id=http://…` — a base URL, e.g. a TLS
//! terminator in front of that replica's listener. The address is stored as
//! given (URLs normalised) in the Raft membership, so it only takes effect
//! when the cluster is bootstrapped; see docs/12 "HA over TLS".

use std::collections::BTreeMap;

use openraft::BasicNode;
use reqwest::Url;

use super::NodeId;

/// The URL for `path` on the peer at `addr` (a `BasicNode::addr`).
pub fn peer_url(addr: &str, path: &str) -> String {
    if addr.contains("://") {
        format!("{}{path}", addr.trim_end_matches('/'))
    } else {
        format!("http://{addr}{path}")
    }
}

/// Whether traffic to the peer at `addr` crosses the network unencrypted: plain
/// `http://` (or a bare `host:port`) to anything but a loopback host. Raft RPCs
/// carry the `--ha-token` and all replicated state.
pub fn is_plain_remote(addr: &str) -> bool {
    let Ok(url) = Url::parse(&peer_url(addr, "")) else {
        return false;
    };
    if url.scheme() != "http" {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    match host.trim_matches(['[', ']']).parse::<std::net::IpAddr>() {
        Ok(ip) => !ip.is_loopback(),
        Err(_) => !host.eq_ignore_ascii_case("localhost"),
    }
}

static ALLOW_INSECURE_HA: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Records `--allow-insecure-ha` for the runtime call sites (`POST /admin/ha/members`) that
/// have no `Args`. Set once, at start, by `main`.
pub fn set_allow_insecure_ha(allow: bool) {
    ALLOW_INSECURE_HA.store(allow, std::sync::atomic::Ordering::Relaxed);
}

/// Refuses a peer the `--ha-token` would reach over plain `http://` beyond loopback, unless
/// `--allow-insecure-ha` (recorded by `main`) turns that into a warning.
pub fn check_peer_transport(addr: &str) -> Result<(), String> {
    check_peer_transport_with(
        addr,
        ALLOW_INSECURE_HA.load(std::sync::atomic::Ordering::Relaxed),
    )
}

pub fn check_peer_transport_with(addr: &str, allow_insecure: bool) -> Result<(), String> {
    if !is_plain_remote(addr) {
        return Ok(());
    }
    if allow_insecure {
        tracing::warn!(
            addr,
            "HA traffic (token, replicated state, sealed secrets) crosses plain http (--allow-insecure-ha)"
        );
        return Ok(());
    }
    Err(format!(
        "HA peer {addr} is plain http: the HA token and all replicated state, sealed secrets \
         included, would travel in the clear. Use an https:// address, or pass \
         --allow-insecure-ha if this network is private"
    ))
}

/// Parse `--ha-peers` into the bootstrap membership.
pub fn parse_peers(raw: &[String]) -> anyhow::Result<BTreeMap<NodeId, BasicNode>> {
    let mut peers = BTreeMap::new();
    for pair in raw {
        let (id, addr) = pair
            .split_once('=')
            .ok_or_else(|| anyhow::anyhow!("--ha-peers entry {pair:?} is not id=host:port"))?;
        let id: NodeId = id
            .parse()
            .map_err(|e| anyhow::anyhow!("--ha-peers entry {pair:?} has an invalid id: {e}"))?;
        let addr = if addr.contains("://") {
            normalise_url(addr)
                .map_err(|why| anyhow::anyhow!("--ha-peers entry {pair:?}: {why}"))?
        } else {
            addr.to_string()
        };
        peers.insert(id, BasicNode::new(addr));
    }
    Ok(peers)
}

/// Whether `addr` is something to send the `--ha-token` to: `host:port` or an
/// `http(s)://host[:port]` base URL, with no user info, path, query or
/// fragment (`http://host/x?` would hand the caller the request path).
pub fn validate_addr(addr: &str) -> Result<(), String> {
    let as_url = if addr.contains("://") {
        addr.to_owned()
    } else {
        format!("http://{addr}")
    };
    normalise_url(&as_url).map(|_| ())
}

/// `scheme://host[:port]` with no trailing slash, or why `addr` can't be one.
fn normalise_url(addr: &str) -> Result<String, String> {
    let url = Url::parse(addr).map_err(|e| format!("not a valid URL: {e}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!(
            "scheme must be http or https, not {:?}",
            url.scheme()
        ));
    }
    if url.host_str().is_none() {
        return Err("a host is required".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("user info is not allowed".into());
    }
    if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
        return Err("only scheme://host[:port] is allowed (no path, query or fragment)".into());
    }
    Ok(url.as_str().trim_end_matches('/').to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_raft_token_does_not_go_to_a_plain_http_peer_beyond_loopback() {
        // (The opt-out is a process-wide flag set by `main`; it is never set in unit tests.)
        for bad in ["10.0.0.2:9901", "http://ctl-2:9901", "ctl-2.internal:9901"] {
            let e = check_peer_transport(bad).unwrap_err();
            assert!(e.contains("--allow-insecure-ha"), "{bad}: {e}");
            assert!(!e.contains("--allow-insecure-controller"), "{bad}: {e}");
            // The opt-out is its own flag, not the controller one.
            assert!(check_peer_transport_with(bad, true).is_ok(), "{bad}");
        }
        for ok in [
            "https://ctl-2:8443",
            "127.0.0.1:9901",
            "localhost:9901",
            "[::1]:9901",
        ] {
            assert!(check_peer_transport(ok).is_ok(), "{ok}");
        }
    }

    #[test]
    fn a_member_address_is_a_bare_host_port_or_a_base_url() {
        for ok in [
            "10.0.0.1:8443",
            "ctl-2:8443",
            "https://ctl-2:8443",
            "http://[::1]:80/",
        ] {
            assert!(validate_addr(ok).is_ok(), "{ok}");
        }
        for bad in [
            "http://host/x?",
            "https://host/path",
            "http://user:pw@host:1",
            "ftp://host:1",
            "host:1/x",
            "host:1?q=1",
            "",
            "://",
        ] {
            assert!(validate_addr(bad).is_err(), "{bad}");
        }
    }

    fn raw(entries: &[&str]) -> Vec<String> {
        entries
            .iter()
            .map(std::string::ToString::to_string)
            .collect()
    }

    fn err(entry: &str) -> String {
        parse_peers(&raw(&[entry])).unwrap_err().to_string()
    }

    #[test]
    fn legacy_entries_stay_plain_http() {
        assert_eq!(
            peer_url("127.0.0.1:9901", "/raft/vote"),
            "http://127.0.0.1:9901/raft/vote"
        );
        assert_eq!(
            peer_url("[::1]:9911", "/raft/vote"),
            "http://[::1]:9911/raft/vote"
        );
        let peers = parse_peers(&raw(&["1=127.0.0.1:9901"])).unwrap();
        assert_eq!(peers[&1].addr, "127.0.0.1:9901");
    }

    #[test]
    fn url_entries_are_normalised() {
        let peers = parse_peers(&raw(&[
            "1=HTTPS://Localhost:8443/",
            "2=https://ctl.example",
        ]))
        .unwrap();
        assert_eq!(peers[&1].addr, "https://localhost:8443");
        assert_eq!(peers[&2].addr, "https://ctl.example");
        assert_eq!(
            peer_url("https://localhost:8443", "/raft/append"),
            "https://localhost:8443/raft/append"
        );
    }

    #[test]
    fn bad_url_entries_are_rejected() {
        for entry in [
            "1=ftp://h:1",
            "1=https://h:1/x",
            "1=https://h:1/?q=1",
            "1=https://u@h:1",
        ] {
            let e = err(entry);
            assert!(
                e.starts_with(&format!("--ha-peers entry {entry:?}: ")),
                "{entry}: {e}"
            );
        }
    }

    #[test]
    fn only_non_loopback_plain_http_is_flagged() {
        for plain in [
            "10.0.0.5:9901",
            "http://ctl.example:80",
            "http://[2001:db8::1]:9",
        ] {
            assert!(is_plain_remote(plain), "{plain}");
        }
        for fine in [
            "127.0.0.1:9901",
            "[::1]:9911",
            "localhost:9901",
            "http://LOCALHOST:9901",
            "https://ctl.example",
            "https://10.0.0.5:8443",
        ] {
            assert!(!is_plain_remote(fine), "{fine}");
        }
    }

    #[test]
    fn entries_without_an_id_are_rejected() {
        assert!(err("127.0.0.1:1").contains("is not id=host:port"));
    }
}
