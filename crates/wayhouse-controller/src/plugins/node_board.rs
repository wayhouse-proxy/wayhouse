//! The edge-node board: what each proxy says about itself (`node` in `POST /backend-health`).
//!
//! The leader keeps the latest report of every proxy by instance name, in memory only (the
//! same model as the backend-health board). A node that stops reporting is kept for
//! [`KEEP_FOR`] so a reader sees it as down instead of the node vanishing, then forgotten.
//! A leader starts empty and refills from the proxies' next reports, so the board is
//! [`NodeSnapshot::warm`] only once it has led for [`WARM_AFTER`]: a reader must change
//! nothing while it is not.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A node counts as up while its last report is younger than this (three 15 s heartbeats).
pub const FRESH_FOR: Duration = Duration::from_secs(45);
/// A silent node stays on the board this long, shown as down.
pub const KEEP_FOR: Duration = Duration::from_secs(600);
/// The board is complete this long after its controller became leader (two report intervals).
pub const WARM_AFTER: Duration = Duration::from_secs(30);
/// Most nodes on the board.
pub const MAX_NODES: usize = 256;
/// Most public addresses one node may report.
pub const MAX_ADDRS: usize = 8;

/// What one proxy says about itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeReport {
    pub instance: String,
    pub region: Option<String>,
    pub tags: BTreeMap<String, String>,
    pub public_addrs: Vec<IpAddr>,
    pub ready: bool,
    pub draining: bool,
}

/// One node as a reader sees it. `up` is the single definition of "the node is up":
/// a fresh report, ready and not draining.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeView {
    pub report: NodeReport,
    pub up: bool,
    /// Unix seconds of the last report.
    pub last_seen: u64,
    /// Unix seconds since `up` last changed.
    pub since: u64,
}

/// The board at one moment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeSnapshot {
    pub warm: bool,
    pub as_of: u64,
    pub nodes: Vec<NodeView>,
}

/// Why a report was refused.
#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    Instance,
    Labels(String),
    Addrs,
    Full,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Instance => write!(f, "node.instance is empty or over 128 bytes"),
            Self::Labels(e) => write!(f, "node labels: {e}"),
            Self::Addrs => write!(f, "node.public_addrs holds more than {MAX_ADDRS} addresses"),
            Self::Full => write!(f, "the node board is full"),
        }
    }
}

struct Entry {
    report: NodeReport,
    seen: Instant,
    last_seen: u64,
    /// Unix seconds `up` last changed, as of the last report.
    since: u64,
}

#[derive(Default)]
struct Inner {
    nodes: BTreeMap<String, Entry>,
    /// When this controller became leader, or `None` while it is not.
    led_since: Option<Instant>,
}

/// Shared handle to the board.
#[derive(Clone, Default)]
pub struct NodeBoard(Arc<Mutex<Inner>>);

fn up_now(e: &Entry, now: Instant) -> bool {
    now.duration_since(e.seen) < FRESH_FOR && e.report.ready && !e.report.draining
}

impl NodeBoard {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Tells the board whether this controller leads. Losing the lead empties it, so a
    /// later leader term starts cold and warms up again.
    pub fn lead(&self, leading: bool, now: Instant) {
        let mut inner = self.lock();
        match (leading, inner.led_since) {
            (true, None) => inner.led_since = Some(now),
            (false, Some(_)) => {
                inner.led_since = None;
                inner.nodes.clear();
            }
            _ => {}
        }
    }

    /// Records a node's report, replacing its earlier one.
    pub fn report(&self, node: NodeReport, now: Instant, unix: u64) -> Result<(), Refused> {
        if node.instance.is_empty() || node.instance.len() > 128 {
            return Err(Refused::Instance);
        }
        wayhouse_http::labels::check_labels(node.region.as_deref(), &node.tags)
            .map_err(Refused::Labels)?;
        if node.public_addrs.len() > MAX_ADDRS {
            return Err(Refused::Addrs);
        }
        let mut inner = self.lock();
        if !inner.nodes.contains_key(&node.instance) && inner.nodes.len() >= MAX_NODES {
            // Full: make room by dropping the longest-silent node that is already down.
            // Names are unverified, so a flood of fake ones must not lock real nodes out;
            // fresh, up nodes are never evicted.
            let oldest_down = inner
                .nodes
                .iter()
                .filter(|(_, e)| !up_now(e, now))
                .min_by_key(|(_, e)| e.seen)
                .map(|(k, _)| k.clone());
            match oldest_down {
                Some(k) => {
                    inner.nodes.remove(&k);
                }
                None => return Err(Refused::Full),
            }
        }
        let key = node.instance.clone();
        let mut entry = Entry {
            report: node,
            seen: now,
            last_seen: unix,
            since: unix,
        };
        if let Some(old) = inner.nodes.get(&key) {
            // Judge the old report as of now: after a silent gap it was down, whatever it said.
            if up_now(old, now) == up_now(&entry, now) {
                entry.since = Self::since_of(old, now, unix);
            }
        }
        inner.nodes.insert(key, entry);
        Ok(())
    }

    /// When `up` last changed: a node that said "up" and then went quiet changed state
    /// when its freshness ran out.
    fn since_of(e: &Entry, now: Instant, unix: u64) -> u64 {
        let said_up = e.report.ready && !e.report.draining;
        if said_up && !up_now(e, now) {
            (e.last_seen + FRESH_FOR.as_secs()).min(unix)
        } else {
            e.since
        }
    }

    /// Forgets nodes silent for longer than [`KEEP_FOR`].
    pub fn sweep(&self, now: Instant) {
        self.lock()
            .nodes
            .retain(|_, e| now.duration_since(e.seen) < KEEP_FOR);
    }

    /// Every node, instance order.
    pub fn snapshot(&self, now: Instant, unix: u64) -> NodeSnapshot {
        let inner = self.lock();
        let warm = inner
            .led_since
            .is_some_and(|t| now.duration_since(t) >= WARM_AFTER);
        let nodes = inner
            .nodes
            .values()
            .map(|e| NodeView {
                report: e.report.clone(),
                up: up_now(e, now),
                last_seen: e.last_seen,
                since: Self::since_of(e, now, unix),
            })
            .collect();
        NodeSnapshot {
            warm,
            as_of: unix,
            nodes,
        }
    }

    /// Instance names, for tests and logs.
    #[cfg(test)]
    fn names(&self) -> std::collections::BTreeSet<String> {
        self.lock().nodes.keys().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(name: &str) -> NodeReport {
        NodeReport {
            instance: name.into(),
            region: Some("eu".into()),
            tags: BTreeMap::new(),
            public_addrs: vec!["203.0.113.10".parse().unwrap()],
            ready: true,
            draining: false,
        }
    }

    #[test]
    fn a_fresh_ready_node_is_up_and_a_silent_one_goes_down_then_is_forgotten() {
        let b = NodeBoard::default();
        let t = Instant::now();
        b.report(node("fra-1"), t, 1000).unwrap();
        let s = b.snapshot(t + Duration::from_secs(10), 1010);
        assert!(s.nodes[0].up);
        // 46 s of silence: down, shown, with `since` at the moment freshness ran out.
        let s = b.snapshot(t + Duration::from_secs(46), 1046);
        assert!(!s.nodes[0].up);
        assert_eq!(s.nodes[0].since, 1045);
        assert_eq!(s.nodes[0].last_seen, 1000);
        b.sweep(t + Duration::from_secs(599));
        assert_eq!(b.names().len(), 1);
        b.sweep(t + Duration::from_secs(601));
        assert!(b.names().is_empty());
    }

    #[test]
    fn draining_or_not_ready_is_down_at_once_and_since_tracks_the_change() {
        let b = NodeBoard::default();
        let t = Instant::now();
        b.report(node("a"), t, 1000).unwrap();
        let mut d = node("a");
        d.draining = true;
        b.report(d, t + Duration::from_secs(5), 1005).unwrap();
        let v = &b.snapshot(t + Duration::from_secs(5), 1005).nodes[0];
        assert!(!v.up);
        assert_eq!(v.since, 1005);
        // The same word again does not move `since`.
        let mut d = node("a");
        d.ready = false;
        b.report(d, t + Duration::from_secs(20), 1020).unwrap();
        assert_eq!(
            b.snapshot(t + Duration::from_secs(20), 1020).nodes[0].since,
            1005
        );
        // And back up.
        b.report(node("a"), t + Duration::from_secs(30), 1030)
            .unwrap();
        let v = &b.snapshot(t + Duration::from_secs(30), 1030).nodes[0];
        assert!(v.up);
        assert_eq!(v.since, 1030);
    }

    #[test]
    fn since_restarts_when_a_node_returns_after_a_silent_gap() {
        let b = NodeBoard::default();
        let t = Instant::now();
        b.report(node("a"), t, 1000).unwrap();
        b.report(node("a"), t + Duration::from_secs(100), 1100)
            .unwrap();
        let v = &b.snapshot(t + Duration::from_secs(100), 1100).nodes[0];
        assert!(v.up);
        assert_eq!(v.since, 1100);
    }

    #[test]
    fn a_full_board_evicts_the_longest_down_node_and_never_a_fresh_one() {
        let b = NodeBoard::default();
        let t = Instant::now();
        for i in 0..MAX_NODES {
            b.report(node(&format!("n{i}")), t, 1).unwrap();
        }
        // All fresh: refused. A minute later all are silent: the newcomer evicts one.
        assert_eq!(b.report(node("new"), t, 1), Err(Refused::Full));
        let later = t + Duration::from_secs(60);
        b.report(node("keeper"), later, 61).unwrap();
        assert!(b.names().contains("keeper") && b.names().len() == MAX_NODES);
        // The one evicted was down; fresh `keeper` stays through more newcomers.
        for i in 0..MAX_NODES {
            let _ = b.report(node(&format!("m{i}")), later, 61);
        }
        assert!(b.names().contains("keeper"));
        assert!(b.names().len() <= MAX_NODES);
    }

    #[test]
    fn the_board_is_warm_only_after_a_lead_of_thirty_seconds_and_cold_again_after_losing_it() {
        let b = NodeBoard::default();
        let t = Instant::now();
        assert!(!b.snapshot(t, 1).warm);
        b.lead(true, t);
        b.report(node("a"), t, 1).unwrap();
        assert!(!b.snapshot(t + Duration::from_secs(29), 30).warm);
        assert!(b.snapshot(t + Duration::from_secs(30), 31).warm);
        // Staying leader does not restart the clock.
        b.lead(true, t + Duration::from_secs(40));
        assert!(b.snapshot(t + Duration::from_secs(41), 42).warm);
        // Losing the lead empties the board; a new term warms up again.
        b.lead(false, t + Duration::from_secs(50));
        assert!(b.snapshot(t + Duration::from_secs(51), 52).nodes.is_empty());
        b.lead(true, t + Duration::from_secs(60));
        assert!(!b.snapshot(t + Duration::from_secs(61), 62).warm);
    }

    #[test]
    fn bad_reports_are_refused_and_the_board_is_bounded() {
        let b = NodeBoard::default();
        let t = Instant::now();
        assert_eq!(b.report(node(""), t, 1), Err(Refused::Instance));
        assert_eq!(
            b.report(node(&"x".repeat(129)), t, 1),
            Err(Refused::Instance)
        );
        let mut n = node("a");
        n.region = Some("bad region".into());
        assert!(matches!(b.report(n, t, 1), Err(Refused::Labels(_))));
        let mut n = node("a");
        n.public_addrs = vec!["203.0.113.1".parse().unwrap(); MAX_ADDRS + 1];
        assert_eq!(b.report(n, t, 1), Err(Refused::Addrs));
        for i in 0..MAX_NODES {
            b.report(node(&format!("n{i}")), t, 1).unwrap();
        }
        assert_eq!(b.report(node("extra"), t, 1), Err(Refused::Full));
        // A known name still reports.
        b.report(node("n0"), t, 2).unwrap();
    }
}
