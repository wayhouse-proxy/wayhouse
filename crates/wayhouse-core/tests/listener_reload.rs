//! Listener reload edge cases: a cancelled reload must not strand the groups it
//! was stopping (#260), and a UDP hand-off must not wait on workers that keep
//! their port (#258).

mod common;
use common::{free_tcp_addr, free_udp_addr};
use std::time::{Duration, Instant};

use tokio::net::UdpSocket;

use wayhouse_config::parse_str;
use wayhouse_core::{Runtime, Snapshot};

/// #260: a reload that is cancelled while it awaits the groups it stopped must
/// leave them with the manager, so a later shutdown still stops every one.
/// Before the fix the local `Vec` was dropped with the future, which detached
/// every group that had not been signalled yet and left its port bound.
#[tokio::test]
async fn a_cancelled_reload_leaves_stopped_groups_to_stop_all() {
    let (a, b, c) = (free_tcp_addr(), free_tcp_addr(), free_tcp_addr());
    let cfg1 = parse_str(&format!(
        r#"
pools:
  - name: p
    targets: ["127.0.0.1:9"]
    health_check:
      type: none
listeners:
  - name: a
    bind: "{a}"
    pool: p
  - name: b
    bind: "{b}"
    pool: p
  - name: c
    bind: "{c}"
    pool: p
"#
    ))
    .unwrap();
    let runtime = Runtime::start(Snapshot::from_config(&cfg1), std::sync::Arc::default(), 1);
    let handle = runtime.handle();

    // Only `c` stays; `a` and `b` are stopped.
    let cfg2 = parse_str(&format!(
        r#"
pools:
  - name: p
    targets: ["127.0.0.1:9"]
    health_check:
      type: none
listeners:
  - name: c
    bind: "{c}"
    pool: p
"#
    ))
    .unwrap();
    handle.store(Snapshot::build_with_overlay(
        &cfg2,
        Some(&handle.current()),
        handle.backend_overlay(),
    ));
    // Cancel the reload at its first await.
    let _ = tokio::time::timeout(Duration::ZERO, handle.reconcile_listeners()).await;
    runtime.shutdown().await;

    for addr in [a, b] {
        let mut bound = false;
        for _ in 0..40 {
            if std::net::TcpListener::bind(addr).is_ok() {
                bound = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(bound, "a worker still holds {addr} after shutdown");
    }
}

/// #258: of a UDP group with two binds, only the one the successor takes over
/// leaves at once; the other keeps draining its live session. The reload must
/// not wait the full hand-off limit on that worker.
#[tokio::test]
async fn a_hand_off_does_not_wait_for_workers_that_keep_their_port() {
    // Two adjacent free ports: the group binds both, the successor only `keep`.
    let (keep, drop_) = loop {
        let a = free_udp_addr();
        if a.port() < u16::MAX
            && std::net::UdpSocket::bind(std::net::SocketAddr::new(a.ip(), a.port() + 1)).is_ok()
        {
            break (a, std::net::SocketAddr::new(a.ip(), a.port() + 1));
        }
    };
    let backend = free_udp_addr();
    let echo = UdpSocket::bind(backend).await.unwrap();
    tokio::spawn(async move {
        let mut buf = [0u8; 64];
        while let Ok((n, from)) = echo.recv_from(&mut buf).await {
            let _ = echo.send_to(&buf[..n], from).await;
        }
    });
    let yaml = |binds: &str, extra: &str| {
        format!(
            r#"
pools:
  - name: p
    targets: ["{backend}"]
    health_check:
      type: none
listeners:
  - name: l
    bind: "{binds}"
    protocol: udp
    pool: p
{extra}"#
        )
    };
    let cfg1 = parse_str(&yaml(&format!("{keep}-{}", drop_.port()), "")).unwrap();
    let runtime = Runtime::start(Snapshot::from_config(&cfg1), std::sync::Arc::default(), 1);
    let handle = runtime.handle();

    // A chatty client on the port the successor will not take over.
    let client = std::sync::Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    client.connect(drop_).await.unwrap();
    let mut buf = [0u8; 64];
    for _ in 0..40 {
        if client.send(b"hb").await.is_ok()
            && tokio::time::timeout(Duration::from_millis(250), client.recv(&mut buf))
                .await
                .is_ok_and(|r| r.is_ok())
        {
            break;
        }
    }
    let pinger = {
        let client = client.clone();
        tokio::spawn(async move {
            loop {
                let _ = client.send(b"hb").await;
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
    };

    // The successor keeps only `keep`, with a changed rate limit.
    let cfg2 = parse_str(&yaml(
        &keep.to_string(),
        "    rate_limit:\n      per_ip: { rate: 1000, burst: 1000 }\n",
    ))
    .unwrap();
    handle.store(Snapshot::build_with_overlay(
        &cfg2,
        Some(&handle.current()),
        handle.backend_overlay(),
    ));
    let t = Instant::now();
    let out = handle.reconcile_listeners().await;
    let took = t.elapsed();
    pinger.abort();
    assert_eq!(out.stopped, 1);
    assert!(
        took < Duration::from_millis(400),
        "reload waited {took:?} on a worker that keeps its port"
    );
}

/// A parked listener (`enabled: false`) holds no port; switching it on binds it, parking it again
/// frees the port. Reload-level, so it covers what config validation alone does not.
#[tokio::test]
async fn a_parked_listener_binds_nothing_until_it_is_switched_on() {
    let (a, b) = (free_tcp_addr(), free_tcp_addr());
    let config = |a_enabled: bool| {
        parse_str(&format!(
            r#"
schema_version: 4
pools:
  - name: p
    targets: ["127.0.0.1:9"]
    health_check:
      type: none
listeners:
  - name: a
    bind: "{a}"
    pool: p
    enabled: {a_enabled}
  - name: b
    bind: "{b}"
    pool: p
"#
        ))
        .unwrap()
    };
    let runtime = Runtime::start(
        Snapshot::from_config(&config(false)),
        std::sync::Arc::default(),
        1,
    );
    let handle = runtime.handle();
    let bindable = |addr| std::net::TcpListener::bind(addr).is_ok();
    assert!(bindable(a), "a parked listener must not hold its port");
    assert!(!bindable(b), "the other listener runs");

    for (enabled, want_free) in [(true, false), (false, true)] {
        handle.store(Snapshot::build_with_overlay(
            &config(enabled),
            Some(&handle.current()),
            handle.backend_overlay(),
        ));
        let reconciled = handle.reconcile_listeners().await;
        assert!(reconciled.failed.is_empty(), "{:?}", reconciled.failed);
        let mut ok = false;
        for _ in 0..40 {
            if bindable(a) == want_free {
                ok = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(ok, "enabled={enabled}: port free should be {want_free}");
    }
    runtime.shutdown().await;
}

/// A UDP proxy on `binds` (listener name, bind) in front of one echo backend.
fn udp_config(backend: std::net::SocketAddr, binds: &[(&str, String)]) -> wayhouse_config::Config {
    use std::fmt::Write;
    let mut yaml = format!(
        "pools:\n  - name: p\n    targets: [\"{backend}\"]\n    health_check: {{ type: none }}\nlisteners:\n"
    );
    for (name, bind) in binds {
        let _ = writeln!(
            yaml,
            "  - {{ name: {name}, bind: \"{bind}\", protocol: udp, pool: p }}"
        );
    }
    parse_str(&yaml).unwrap()
}

async fn spawn_udp_echo() -> std::net::SocketAddr {
    let echo = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = echo.local_addr().unwrap();
    tokio::spawn(async move {
        let mut buf = [0u8; 64];
        while let Ok((n, from)) = echo.recv_from(&mut buf).await {
            let _ = echo.send_to(&buf[..n], from).await;
        }
    });
    addr
}

/// Whether a client on a fresh port gets an echo from `to` within `tries` datagrams.
async fn answered(to: std::net::SocketAddr, tries: u32) -> Option<UdpSocket> {
    let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    client.connect(to).await.unwrap();
    for _ in 0..tries {
        let _ = client.send(b"hb").await;
        if let Ok(Ok(_)) =
            tokio::time::timeout(Duration::from_millis(200), client.recv(&mut [0u8; 64])).await
        {
            return Some(client);
        }
    }
    None
}

async fn reload(
    handle: &wayhouse_core::RuntimeHandle,
    cfg: &wayhouse_config::Config,
) -> wayhouse_core::listeners::Reconciled {
    handle.store(Snapshot::build_with_overlay(
        cfg,
        Some(&handle.current()),
        handle.backend_overlay(),
    ));
    handle.reconcile_listeners().await
}

/// Twelve new clients: with an old worker still in the port's `SO_REUSEPORT` set about half of
/// them would hash to it and never be answered.
async fn all_new_clients_are_served(to: std::net::SocketAddr) {
    for i in 0..12 {
        assert!(
            answered(to, 3).await.is_some(),
            "client {i} was not served on {to}"
        );
    }
}

#[tokio::test]
async fn a_renamed_udp_listener_serves_every_new_client() {
    let (backend, port) = (spawn_udp_echo().await, free_udp_addr());
    let old = udp_config(backend, &[("old", port.to_string())]);
    let runtime = Runtime::start(Snapshot::from_config(&old), std::sync::Arc::default(), 1);
    // Its session keeps the old group draining.
    let _session = answered(port, 40).await.expect("the proxy never answered");

    let new = udp_config(backend, &[("new", port.to_string())]);
    let out = reload(&runtime.handle(), &new).await;
    assert!(out.failed.is_empty(), "{:?}", out.failed);
    all_new_clients_are_served(port).await;
    runtime
        .shutdown_with_grace(Duration::from_millis(100))
        .await;
}

#[tokio::test]
async fn a_udp_listener_can_come_back_while_its_old_self_still_drains() {
    let (backend, port, other) = (spawn_udp_echo().await, free_udp_addr(), free_udp_addr());
    let both = udp_config(
        backend,
        &[("a", port.to_string()), ("b", other.to_string())],
    );
    let runtime = Runtime::start(Snapshot::from_config(&both), std::sync::Arc::default(), 1);
    let _session = answered(port, 40).await.expect("the proxy never answered");

    let without = udp_config(backend, &[("b", other.to_string())]);
    reload(&runtime.handle(), &without).await;
    let out = reload(&runtime.handle(), &both).await;
    assert!(out.failed.is_empty(), "{:?}", out.failed);
    all_new_clients_are_served(port).await;
    runtime
        .shutdown_with_grace(Duration::from_millis(100))
        .await;
}

/// `[::]` also takes IPv4 clients, so it holds the same port as `0.0.0.0`.
#[tokio::test]
async fn a_udp_listener_can_move_from_the_ipv4_to_the_dual_stack_wildcard() {
    if std::net::UdpSocket::bind("[::]:0").is_err() {
        eprintln!("skipped: this host has no IPv6");
        return;
    }
    let (backend, port) = (spawn_udp_echo().await, free_udp_addr());
    let v4 = udp_config(backend, &[("a", format!("0.0.0.0:{}", port.port()))]);
    let runtime = Runtime::start(Snapshot::from_config(&v4), std::sync::Arc::default(), 1);
    let _session = answered(port, 40).await.expect("the proxy never answered");

    let dual = udp_config(backend, &[("a", format!("[::]:{}", port.port()))]);
    let out = reload(&runtime.handle(), &dual).await;
    assert!(out.failed.is_empty(), "{:?}", out.failed);
    all_new_clients_are_served(port).await;
    runtime
        .shutdown_with_grace(Duration::from_millis(100))
        .await;
}
