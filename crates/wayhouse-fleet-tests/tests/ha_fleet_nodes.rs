//! The `fleet_nodes` plugin capability on a three-controller cluster. Proxies' node reports
//! reach the leader through any controller. A plugin that logs what `fleet_nodes_get` returns
//! sees: only nodes inside its approved networks; a drained node down at once; a node that
//! stops reporting down after the stale window but still listed; and after a leader change
//! `warm: false` until the new leader has heard the fleet again (a plugin changes nothing
//! while it is false), then the live nodes only. Plain `cargo test`; takes about three minutes.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use wayhouse_fleet_tests::{
    build_fleet_bins, free_port, spawn_controller_with, wait_http_up, wait_until, Proc,
};

const AUTH_TOKEN: &str = "ha-fleet-nodes-test-client-token";
const PROXY_TOKEN: &str = "proxy-token-0123456789";
const CAPS: &str = r#"{"triggers":{"on_timer":true},"tick_interval_secs":10,"log":true,"fleet_nodes":{"networks":["203.0.113.0/24"],"max_entries":16}}"#;

/// Logs the document `fleet_nodes_get` returns on every tick.
fn watcher_module() -> Vec<u8> {
    let caps = CAPS.replace('"', "\\\"");
    wat::parse_str(format!(
        r#"(module
  (@custom "wayhouse.plugin-abi" "\00\00\04\00")
  (@custom "wayhouse.plugin-caps" "{caps}")
  (import "wayhouse" "log" (func $log (param i32 i32 i32)))
  (import "wayhouse" "fleet_nodes_get" (func $nodes (param i32 i32) (result i32)))
  (memory (export "memory") 1)
  (global $bump (mut i32) (i32.const 16384))
  (func (export "alloc") (param i32) (result i32)
    (local $p i32)
    (local.set $p (global.get $bump))
    (global.set $bump (i32.add (global.get $bump) (local.get 0)))
    (local.get $p))
  (func (export "init") (param i32 i32))
  (func (export "on_timer")
    (local $n i32)
    (local.set $n (call $nodes (i32.const 2048) (i32.const 8192)))
    (if (i32.gt_s (local.get $n) (i32.const 0))
      (then (call $log (i32.const 2) (i32.const 2048) (local.get $n))))))"#
    ))
    .expect("the watcher module assembles")
}

async fn leader_id(http: &reqwest::Client, base: &str) -> Option<u64> {
    let r = http
        .get(format!("{base}/admin/ha/members"))
        .bearer_auth(AUTH_TOKEN)
        .send()
        .await
        .ok()?;
    r.json::<Value>().await.ok()?["leader"].as_u64()
}

fn node(instance: &str, region: &str, addr: &str, draining: bool) -> Value {
    json!({"instance": instance, "region": region, "tags": {}, "public_addrs": [addr],
           "ready": true, "draining": draining})
}

/// The documents the plugin logged on the node that answers `status`, oldest first.
async fn docs(http: &reqwest::Client, url: &str) -> Result<Vec<Value>> {
    let r = http.get(url).bearer_auth(AUTH_TOKEN).send().await?;
    if !r.status().is_success() {
        return Ok(Vec::new());
    }
    let v: Value = r.json().await?;
    Ok(v["logs"]
        .as_array()
        .map(|l| {
            l.iter()
                .filter_map(|l| serde_json::from_str(l["msg"].as_str()?).ok())
                .collect()
        })
        .unwrap_or_default())
}

/// `(instance, up)` for each listed node, in the order the host returned them.
fn listed(doc: &Value) -> Vec<(String, bool)> {
    doc["nodes"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|n| {
                    (
                        n["instance"].as_str().unwrap_or_default().to_string(),
                        n["up"] == true,
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test]
async fn a_plugin_sees_the_fleet_and_a_leader_change_is_not_a_blank_fleet() -> Result<()> {
    build_fleet_bins()?;
    let http = wayhouse_http::client();
    let ports = (0..3).map(|_| free_port()).collect::<Result<Vec<_>>>()?;
    let peers = ports
        .iter()
        .enumerate()
        .map(|(i, p)| format!("{}=127.0.0.1:{p}", i + 1))
        .collect::<Vec<_>>()
        .join(",");
    let bases: Vec<String> = ports
        .iter()
        .map(|p| format!("http://127.0.0.1:{p}"))
        .collect();
    let mut procs: Vec<Option<Proc>> = Vec::new();
    let mut dirs = Vec::new();
    for (i, p) in ports.iter().enumerate() {
        let dir = tempfile::tempdir()?;
        let extra = [
            "--ha-node-id",
            &(i + 1).to_string(),
            "--ha-peers",
            &peers,
            "--auth-token",
            AUTH_TOKEN,
            "--proxy-token",
            PROXY_TOKEN,
            "--agent-token",
            "agent-token-0123456789",
            "--tunnel-network",
            "10.62.0.0/24",
            "--plugins",
        ]
        .map(String::from);
        procs.push(Some(spawn_controller_with(
            dir.path(),
            &format!("127.0.0.1:{p}"),
            &extra,
        )?));
        dirs.push(dir);
        wait_http_up(
            &format!("{}/healthz", bases[i]),
            wayhouse_fleet_tests::STARTUP_TIMEOUT,
        )
        .await?;
    }
    wait_until(
        || async {
            let mut seen = Vec::new();
            for b in &bases {
                seen.push(leader_id(&http, b).await);
            }
            Ok(seen[0].is_some() && seen.iter().all(|s| *s == seen[0]))
        },
        Duration::from_secs(20),
        "all nodes agree on a leader",
    )
    .await?;
    let leader = leader_id(&http, &bases[0]).await.context("a leader")? as usize - 1;
    let follower = (leader + 1) % 3;
    let other = 3 - leader - follower;

    // The proxies: one report every 2 s through whichever controller answers.
    let fleet: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let reporter = {
        let (fleet, bases, http) = (fleet.clone(), bases.clone(), http.clone());
        tokio::spawn(async move {
            loop {
                let nodes = fleet.lock().unwrap_or_else(PoisonError::into_inner).clone();
                for n in nodes {
                    let body =
                        json!({"proxy": n["instance"], "full": true, "backends": [], "node": n});
                    for b in &bases {
                        let sent = http
                            .post(format!("{b}/backend-health"))
                            .bearer_auth(PROXY_TOKEN)
                            .header(
                                wayhouse_http::protocol::HEADER,
                                wayhouse_http::protocol::ProtocolVersion::current().to_string(),
                            )
                            .json(&body)
                            .send()
                            .await;
                        if sent.is_ok_and(|r| r.status() == 204) {
                            break;
                        }
                    }
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        })
    };
    let set_fleet =
        |nodes: Vec<Value>| *fleet.lock().unwrap_or_else(PoisonError::into_inner) = nodes;
    set_fleet(vec![
        node("a", "eu", "203.0.113.10", false),
        node("b", "us", "203.0.113.11", false),
        node("c", "us", "198.51.100.5", false),
    ]);

    let up = http
        .post(format!("{}/plugins/modules", bases[follower]))
        .bearer_auth(AUTH_TOKEN)
        .body(watcher_module())
        .send()
        .await?;
    ensure!(up.status() == 201, "upload: {}", up.status());
    let sha = up.json::<Value>().await?["sha256"]
        .as_str()
        .context("sha256")?
        .to_string();
    let installed = http
        .post(format!("{}/plugins", bases[follower]))
        .bearer_auth(AUTH_TOKEN)
        .json(&json!({"name": "watcher", "sha256": sha, "approved": serde_json::from_str::<Value>(CAPS)?}))
        .send()
        .await?;
    ensure!(installed.status() == 201, "install: {}", installed.status());
    let id = installed.json::<Value>().await?["id"]
        .as_str()
        .context("id")?
        .to_string();
    let status = |i: usize| format!("{}/plugins/{id}/status", bases[i]);
    let latest = |i: usize| {
        let (http, url) = (http.clone(), status(i));
        async move { docs(&http, &url).await.map(|d| d.last().cloned()) }
    };

    // Warm after 30 s of leading: both nodes in the approved network, up; the one outside it
    // is not shown at all.
    wait_until(
        || async {
            Ok(latest(follower).await?.is_some_and(|d| {
                d["warm"] == true && listed(&d) == [("a".into(), true), ("b".into(), true)]
            }))
        },
        Duration::from_secs(90),
        "a warm board with a and b up and c hidden",
    )
    .await?;

    // b is drained: down at once, and still listed. a stops reporting: it stays up for the
    // stale window, then is down and still listed.
    set_fleet(vec![
        node("b", "us", "203.0.113.11", true),
        node("c", "us", "198.51.100.5", false),
    ]);
    wait_until(
        || async {
            Ok(latest(follower)
                .await?
                .is_some_and(|d| listed(&d) == [("a".into(), true), ("b".into(), false)]))
        },
        Duration::from_secs(30),
        "b drained while a is still within the stale window",
    )
    .await?;
    wait_until(
        || async {
            Ok(latest(follower)
                .await?
                .is_some_and(|d| listed(&d) == [("a".into(), false), ("b".into(), false)]))
        },
        Duration::from_secs(90),
        "a silent past the stale window, still listed, down",
    )
    .await?;

    // The leader dies. The new leader has heard nobody yet: it must say so (`warm: false`)
    // rather than show an empty or partial fleet as the truth. Then, 30 s on, only the nodes
    // that reported to it.
    set_fleet(vec![
        node("b", "us", "203.0.113.11", false),
        node("d", "eu", "203.0.113.12", false),
    ]);
    procs[leader].take().context("leader proc")?.kill().await?;
    wait_until(
        || async {
            let l = leader_id(&http, &bases[follower]).await;
            Ok(l.is_some_and(|l| l as usize - 1 != leader))
        },
        Duration::from_secs(30),
        "a new leader is elected",
    )
    .await?;
    wait_until(
        || async { Ok(!docs(&http, &status(other)).await?.is_empty()) },
        Duration::from_secs(60),
        "the new leader's plugin ticks",
    )
    .await?;
    let first = docs(&http, &status(other)).await?.remove(0);
    ensure!(
        first["warm"] == false,
        "the new leader's first picture must not be warm: {first}"
    );
    wait_until(
        || async {
            Ok(latest(other).await?.is_some_and(|d| {
                d["warm"] == true && listed(&d) == [("b".into(), true), ("d".into(), true)]
            }))
        },
        Duration::from_secs(90),
        "the new leader's warm board shows b and d up and not the silent a",
    )
    .await?;

    reporter.abort();
    drop(procs);
    Ok(())
}
