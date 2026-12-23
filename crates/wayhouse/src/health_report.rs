//! Reports this proxy's backend health to the controller (`POST /backend-health`), the feed
//! behind the plugin `backend_health` event (ABI 0.3, `docs/plugins.md`).
//!
//! Every [`CHECK_EVERY`] the proxy reads its backends' health; a changed picture is sent at
//! once and an unchanged one every [`HEARTBEAT`], so the controller (which forgets a proxy
//! after three minutes of silence) keeps it. Each report is a full snapshot and also
//! carries a `node` object (who this proxy is, where players reach it, ready/draining),
//! which the controller's edge-node board reads; it counts a node down after three missed
//! heartbeats. A controller without
//! plugins answers 501 or 404 and is left alone for a while.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::time::Duration;

use serde::Serialize;
use wayhouse_core::RuntimeHandle;

const CHECK_EVERY: Duration = Duration::from_secs(5);
/// How often an unchanged report is sent: three misses make the controller call the node down.
const HEARTBEAT: Duration = Duration::from_secs(15);
/// Short: see the test `a_proxy_is_back_before_the_controller_trusts_its_node_list`.
const NOT_SUPPORTED_BACKOFF: Duration = Duration::from_secs(15);
/// The controller's per-report cap; more backends than this are left out of the report.
const MAX_REPORT: usize = 4096;

#[derive(Serialize)]
struct Report<'a> {
    proxy: &'a str,
    full: bool,
    backends: Vec<Item>,
    node: Node<'a>,
}

/// Who this proxy is, fixed at start (`--region`, `--tag`, `--public-addr`).
pub struct NodeInfo {
    /// `--aggregator-instance`, else the proxy's name.
    pub instance: Option<String>,
    pub region: Option<String>,
    pub tags: BTreeMap<String, String>,
    pub public_addrs: Vec<IpAddr>,
}

#[derive(Serialize, PartialEq, Eq)]
struct Node<'a> {
    instance: &'a str,
    region: Option<&'a str>,
    tags: &'a BTreeMap<String, String>,
    public_addrs: &'a [IpAddr],
    ready: bool,
    draining: bool,
}

#[derive(Serialize, PartialEq, Eq, Clone)]
struct Item {
    addr: String,
    up: bool,
}

/// This proxy's name on the controller: the host name when there is one, else a random id.
fn proxy_name() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .filter(|h| !h.is_empty() && h.len() <= 128)
        .unwrap_or_else(|| {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            format!("proxy-{:x}-{nanos:x}", std::process::id())
        })
}

/// The health of every distinct backend, by address. A backend in several pools is down
/// only when it is down in all of them.
fn picture(handle: &RuntimeHandle) -> Vec<Item> {
    let snap = handle.snapshot();
    let mut by_addr: BTreeMap<String, bool> = BTreeMap::new();
    for pool in snap.pools.values() {
        for b in pool.backends() {
            let up = by_addr.entry(b.addr.to_string()).or_insert(false);
            *up |= b.is_healthy();
        }
    }
    by_addr
        .into_iter()
        .take(MAX_REPORT)
        .map(|(addr, up)| Item { addr, up })
        .collect()
}

/// Runs forever.
pub async fn run(
    base_url: String,
    token: wayhouse_http::rotating::Token,
    handle: RuntimeHandle,
    info: NodeInfo,
) {
    let name = proxy_name();
    let instance = info.instance.clone().unwrap_or_else(|| name.clone());
    let url = format!("{base_url}/backend-health");
    let mut last: Option<(Vec<Item>, bool)> = None;
    let mut since_sent = HEARTBEAT;
    // The last refusal logged, so a standing 403 is one line, not one per retry.
    let mut refused: Option<u16> = None;
    loop {
        tokio::time::sleep(CHECK_EVERY).await;
        since_sent += CHECK_EVERY;
        let now = (picture(&handle), handle.ready());
        if last.as_ref() == Some(&now) && since_sent < HEARTBEAT {
            continue;
        }
        let body = Report {
            proxy: &name,
            full: true,
            backends: now.0.clone(),
            node: Node {
                instance: &instance,
                region: info.region.as_deref(),
                tags: &info.tags,
                public_addrs: &info.public_addrs,
                ready: now.1,
                draining: handle.is_draining(),
            },
        };
        let Ok(json) = serde_json::to_vec(&body) else {
            continue;
        };
        let mut req = wayhouse_http::client()
            .post(&url)
            .header("content-type", "application/json")
            .body(json);
        if let Some(token) = &token {
            req = req.bearer_auth(token.signing());
        }
        match req.send().await {
            Ok(r) if r.status().is_success() => {
                refused = None;
                last = Some(now);
                since_sent = Duration::ZERO;
            }
            Ok(r) if matches!(r.status().as_u16(), 501 | 404) => {
                // Plugins are off on this controller (or it is older): ask again a little later.
                tracing::debug!("controller takes no backend health reports");
                tokio::time::sleep(NOT_SUPPORTED_BACKOFF).await;
            }
            Ok(r) => {
                if refused != Some(r.status().as_u16()) {
                    refused = Some(r.status().as_u16());
                    tracing::warn!(status = %r.status(), "backend health report refused; retrying");
                }
            }
            Err(e) => {
                tracing::debug!(error = %wayhouse_http::error_chain(&e), "backend health report failed")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_report_carries_the_node_in_the_shape_the_controller_reads() {
        let tags = BTreeMap::from([("tier".to_string(), "edge".to_string())]);
        let addrs: Vec<IpAddr> = vec![
            "203.0.113.10".parse().unwrap(),
            "2001:db8::10".parse().unwrap(),
        ];
        let report = Report {
            proxy: "h1",
            full: true,
            backends: vec![],
            node: Node {
                instance: "fra-1",
                region: Some("eu"),
                tags: &tags,
                public_addrs: &addrs,
                ready: true,
                draining: false,
            },
        };
        assert_eq!(
            serde_json::to_value(&report).unwrap(),
            serde_json::json!({
                "proxy": "h1", "full": true, "backends": [],
                "node": {"instance": "fra-1", "region": "eu", "tags": {"tier": "edge"},
                         "public_addrs": ["203.0.113.10", "2001:db8::10"],
                         "ready": true, "draining": false}
            })
        );
    }

    #[test]
    fn a_proxy_is_back_before_the_controller_trusts_its_node_list() {
        // The controller calls its list complete 30 s after it starts leading (`WARM_AFTER` in
        // the node board); a proxy still waiting then looks dead to DNS steering.
        assert!(NOT_SUPPORTED_BACKOFF + CHECK_EVERY < Duration::from_secs(30));
    }
}
