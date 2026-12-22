//! The `fleet_nodes` capability (ABI 0.4): which edge nodes a plugin may learn about.
//!
//! The controller keeps a board of the nodes that report themselves (proxies' `node` part of
//! `POST /backend-health`). A plugin reads it with `fleet_nodes_get`, filtered by the
//! networks the operator approved: a node none of whose public addresses lies inside them is
//! not shown, and the addresses shown are only those inside. A plugin therefore cannot learn,
//! or publish to DNS, an address the operator did not approve (docs/plugins.md "Fleet nodes").

use std::collections::BTreeMap;
use std::net::IpAddr;

use serde::{Deserialize, Serialize};

use crate::routes::Net;

/// Most networks a `fleet_nodes` declaration may list.
pub const MAX_FLEET_NETWORKS: usize = 16;
/// Host ceiling on `fleet_nodes.max_entries`.
pub const MAX_FLEET_ENTRIES: usize = 256;

/// What a plugin may learn about.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FleetNodesCap {
    /// Networks (`ip` or `ip/prefix`) the nodes' public addresses must lie in.
    pub networks: Vec<String>,
    /// Most nodes one `fleet_nodes_get` answer lists.
    pub max_entries: usize,
}

/// One edge node as a plugin sees it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct FleetNode {
    pub instance: String,
    pub region: Option<String>,
    /// Self-declared tags, with the operator's tags on top.
    pub tags: BTreeMap<String, String>,
    pub public_addrs: Vec<IpAddr>,
    pub ready: bool,
    pub draining: bool,
    /// The host's one definition of up: a fresh report, ready and not draining.
    pub up: bool,
    /// Unix seconds of the last report.
    pub last_seen: u64,
    /// Unix seconds `up` last changed.
    pub since: u64,
}

/// The answer of `fleet_nodes_get`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct FleetNodes {
    /// `false` while the controller has not led long enough to have heard every node
    /// (after a start or a leader change): a plugin must change nothing then.
    pub warm: bool,
    /// Unix seconds the picture is from.
    pub as_of: u64,
    pub nodes: Vec<FleetNode>,
}

impl FleetNodesCap {
    /// Shape checks on a declaration.
    pub fn validate(&self) -> Result<(), String> {
        if self.networks.is_empty() || self.networks.len() > MAX_FLEET_NETWORKS {
            return Err(format!(
                "fleet_nodes.networks needs 1 to {MAX_FLEET_NETWORKS} entries"
            ));
        }
        for n in &self.networks {
            Net::parse(n)?;
        }
        if self.max_entries == 0 || self.max_entries > MAX_FLEET_ENTRIES {
            return Err(format!(
                "fleet_nodes.max_entries must be 1 to {MAX_FLEET_ENTRIES}"
            ));
        }
        Ok(())
    }

    /// Whether this declaration asks for nothing `approved` does not grant.
    pub fn within(&self, approved: &FleetNodesCap) -> bool {
        let nets: Vec<Net> = approved
            .networks
            .iter()
            .filter_map(|n| Net::parse(n).ok())
            .collect();
        self.max_entries <= approved.max_entries
            && self.networks.iter().all(|n| {
                Net::parse(n)
                    .ok()
                    .is_some_and(|want| nets.iter().any(|a| a.covers(&want)))
            })
    }

    /// What a plugin may see: nodes with a public address inside the networks, showing only
    /// those addresses, up nodes first then by instance name, at most `max_entries`.
    pub fn visible(&self, all: &FleetNodes) -> FleetNodes {
        let nets: Vec<Net> = self
            .networks
            .iter()
            .filter_map(|n| Net::parse(n).ok())
            .collect();
        let mut nodes: Vec<FleetNode> = all
            .nodes
            .iter()
            .filter_map(|n| {
                let addrs: Vec<IpAddr> = n
                    .public_addrs
                    .iter()
                    .copied()
                    .filter(|a| nets.iter().any(|net| net.contains(*a)))
                    .collect();
                (!addrs.is_empty()).then(|| FleetNode {
                    public_addrs: addrs,
                    ..n.clone()
                })
            })
            .collect();
        // Up nodes first, so a cut at `max_entries` drops dead nodes before live ones.
        nodes.sort_by(|a, b| b.up.cmp(&a.up).then_with(|| a.instance.cmp(&b.instance)));
        nodes.truncate(self.max_entries);
        FleetNodes {
            warm: all.warm,
            as_of: all.as_of,
            nodes,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cap() -> FleetNodesCap {
        FleetNodesCap {
            networks: vec!["203.0.113.0/24".into(), "2001:db8::/48".into()],
            max_entries: 2,
        }
    }

    fn node(name: &str, addrs: &[&str]) -> FleetNode {
        FleetNode {
            instance: name.into(),
            region: Some("eu".into()),
            tags: BTreeMap::new(),
            public_addrs: addrs.iter().map(|a| a.parse().unwrap()).collect(),
            ready: true,
            draining: false,
            up: true,
            last_seen: 5,
            since: 1,
        }
    }

    #[test]
    fn a_node_outside_the_networks_is_hidden_and_foreign_addresses_are_cut() {
        let all = FleetNodes {
            warm: true,
            as_of: 9,
            nodes: vec![
                node("c", &["198.51.100.1"]),
                node("b", &["203.0.113.2", "198.51.100.2", "2001:db8::2"]),
                node("a", &["203.0.113.1"]),
                node("d", &["203.0.113.4"]),
            ],
        };
        let seen = cap().visible(&all);
        assert!(seen.warm);
        assert_eq!(seen.as_of, 9);
        let names: Vec<_> = seen.nodes.iter().map(|n| n.instance.as_str()).collect();
        assert_eq!(names, ["a", "b"]);
        // A cut keeps up nodes over down ones.
        let mut crowded = all.clone();
        crowded.nodes[2].up = false; // "a" is down
        let names: Vec<_> = cap()
            .visible(&crowded)
            .nodes
            .iter()
            .map(|n| n.instance.clone())
            .collect();
        assert_eq!(names, ["b", "d"]);
        let b: Vec<String> = seen.nodes[1]
            .public_addrs
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(b, ["203.0.113.2", "2001:db8::2"]);
    }

    #[test]
    fn a_declaration_beyond_the_approval_or_a_bad_one_is_refused() {
        assert!(cap().validate().is_ok());
        assert!(cap().within(&cap()));
        let wide = FleetNodesCap {
            networks: vec!["203.0.0.0/16".into()],
            ..cap()
        };
        assert!(!wide.within(&cap()));
        let more = FleetNodesCap {
            max_entries: 3,
            ..cap()
        };
        assert!(!more.within(&cap()));
        for bad in [
            FleetNodesCap {
                networks: vec![],
                ..cap()
            },
            FleetNodesCap {
                networks: vec!["0.0.0.0/0".into()],
                ..cap()
            },
            FleetNodesCap {
                max_entries: 0,
                ..cap()
            },
            FleetNodesCap {
                max_entries: MAX_FLEET_ENTRIES + 1,
                ..cap()
            },
        ] {
            assert!(bad.validate().is_err());
        }
    }
}
