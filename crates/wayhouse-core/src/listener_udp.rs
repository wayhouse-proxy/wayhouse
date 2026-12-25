//! The UDP listener and its per-worker session table.
//!
//! One task runs per (listener × worker), each with its own `SO_REUSEPORT`
//! datagram socket, so the kernel pins a given client 4-tuple to a single
//! worker. The session table is therefore **worker-local and lock-free**.
//!
//! Per session we bind one upstream socket `connect(2)`-ed to the chosen
//! backend, so replies come back on the right socket without a table lookup; a
//! small task pumps that socket back to the client. A [`BackendGuard`] is held
//! for the session lifetime (so `least_conn` counts sessions and per-backend
//! caps apply), released on idle-eviction or listener shutdown.
//!
//! **Prefix mode** (`ListenerConfig::prefix`): the socket is wildcard-bound and
//! carries `IP_PKTINFO` / `IPV6_RECVPKTINFO`, so one socket serves a whole
//! routed prefix. Each datagram's real destination address is read from the
//! control message and fed to routing (the `dst` matcher); replies go back out
//! with that same address as the source (`sendmsg` + a pktinfo cmsg).
//! Datagrams to a destination outside the prefix are dropped. Sessions are then
//! keyed by `(client, dst)`. Without prefix mode nothing changes: plain
//! `recv_from` / `send_to`, sessions keyed by client only.
//!
//! The ingress path batches: one `recvmmsg(2)` on Linux pulls up to
//! [`RECV_BATCH`] datagrams per wakeup (see [`RecvBatch`]). Egress batches too
//! (`sendmmsg(2)`, [`send_batch`]): a run of consecutive datagrams of one
//! session goes upstream in one call, and the reply pump moves up to
//! `REPLY_BATCH_SIZE` datagrams per wakeup through a per-thread [`ReplyBatch`].
//! Non-Linux does one datagram per syscall.
//!
//! Idle expiry is a single-level timing wheel ([`IdleWheel`], 1 s slots) —
//! O(slot) work per tick instead of an O(sessions) scan.
//!
//! v0 simplifications still open (see `docs/latency-ledger.md`):
//! - one spawned reply task per session (recorded in the latency ledger);
//! - the stickiness table is bounded by a hard cap and cleared wholesale when
//!   exceeded (no LRU).
//!
//! Amplification guard: the proxy only ever sends toward a client that has an
//! established session, i.e. that sent us a datagram first.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{self, IoSlice, IoSliceMut};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::fd::{AsRawFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use tokio::io::Interest;
use tokio::net::UdpSocket;
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{interval, MissedTickBehavior};

use wayhouse_config::{Action, ListenerConfig, RouteHint};

use crate::drain::{ConnGuard, ConnTracker};
use crate::error::ListenerError;
use crate::flags::on;
use crate::geo::GeoDb;
use crate::limits::{GlobalLimits, LimitGuard};
use crate::metrics_defs as m;
use crate::net::{bind_transparent_udp, UdpMode};
use crate::pool::{Backend, BackendGuard};
use crate::ratelimit::RateLimiter;
use crate::resolver::{resolve_route, Resolvers, Routed};
use crate::route_hint::RouteHints;
use crate::snapshot::Snapshot;
use crate::sniff::Sniffers;
use crate::src_conns::{SourceGuard, SourceLimiter};
use crate::util::{is_proxy_side_error, mono_ms};
use wayhouse_config::features::{ACL, GEO};

/// Max datagram we will relay in either direction.
const MAX_DATAGRAM: usize = 64 * 1024;
/// Idle-eviction timing-wheel tick cadence (also the eviction granularity).
const WHEEL_TICK: Duration = Duration::from_secs(1);
/// Max new sessions per worker whose external resolver call is still in flight.
/// Past it, first datagrams are dropped (`pending_full`): a resolver outage or a
/// spoofed-source flood cannot grow the buffered state without bound.
const PENDING_MAX: usize = 1024;
/// Max datagrams buffered per pending session (the first, plus a few that
/// arrive before the route is known); later ones are dropped (`pending_full`).
const PENDING_PACKETS: usize = 4;
/// Max total bytes buffered across a worker's pending sessions (worst case would
/// otherwise be `PENDING_MAX` × `PENDING_PACKETS` × 64 KiB). Datagrams past it
/// are dropped (`pending_full`).
const PENDING_BYTES_MAX: usize = 1024 * 1024;

/// Session table key: the client address, plus (in prefix / transparent mode)
/// the destination address the datagram was sent to.
type SessionKey = (SocketAddr, Option<SocketAddr>);

struct Session {
    /// Distinguishes this session from an earlier one under the same key, so a
    /// stale [`IdleWheel`] entry never evicts or re-files its replacement.
    id: u64,
    upstream: Arc<UdpSocket>,
    last_ms: Arc<AtomicU64>,
    /// Set by the reply pump when it exits. A session whose pump is gone can no
    /// longer answer its client, so the next client datagram replaces it.
    dead: Arc<AtomicBool>,
    backend: SocketAddr,
    /// Idle-eviction threshold, read once from the routed pool at creation.
    idle_ms: u64,
    /// `None` for a resolver `target` (no pool slot to hold).
    _guard: Option<BackendGuard>,
    /// Backend handle for passive health: a connected UDP socket that draws an
    /// ICMP port-unreachable reports `ConnectionRefused` on send/recv, which we
    /// feed to the health streaks. `None` for a resolver `target`.
    health: Option<Arc<Backend>>,
    /// Keeps this session counted for graceful-shutdown draining.
    _conn_guard: ConnGuard,
    /// Releases the global `max_udp_sessions` slot when the session is evicted.
    _limit_guard: LimitGuard,
    /// Releases the per-source concurrent-session slot when the session is evicted.
    _src_guard: SourceGuard,
    /// Transparent mode: the `IP_TRANSPARENT` socket bound to the original
    /// destination address, from which replies are sent so the client sees them
    /// coming from the address it addressed. Held here to keep it alive.
    _reply_sock: Option<Arc<UdpSocket>>,
    reply_task: JoinHandle<()>,
}

impl Session {
    /// Abort the reply pump and wait until it is gone. The pump holds a clone
    /// of the upstream and listener sockets, so a plain drop (which only
    /// aborts) can leave the listener's `SO_REUSEPORT` socket open a moment
    /// after the worker returned.
    async fn stop(mut self) {
        self.reply_task.abort();
        let _ = (&mut self.reply_task).await;
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.reply_task.abort();
    }
}

/// A new session whose route is being resolved off the receive loop. Holds the
/// session-cap guards so a pending session counts against the same limits.
struct Pending {
    /// Datagrams received so far, in order; the first goes out with the
    /// session's PROXY header, the rest are flushed after it.
    packets: Vec<Vec<u8>>,
    src_guard: SourceGuard,
    limit_guard: LimitGuard,
}

/// The per-datagram destination mechanism a listener's socket needs; the
/// socket itself is bound by `ListenerManager` with this mode.
pub(crate) fn udp_mode(cfg: &ListenerConfig) -> UdpMode {
    if cfg.transparent {
        UdpMode::Transparent
    } else if cfg.prefix.is_some() {
        UdpMode::Prefix
    } else {
        UdpMode::Plain
    }
}

// Plumbing entry point: each argument is a distinct shared handle wired in by
// `ListenerManager::spawn_group` (its only caller), which also binds `socket`
// (see `net::bind_reuseport_udp`) so a bind failure surfaces before any task runs.
#[allow(clippy::too_many_arguments)]
pub async fn run_udp_listener(
    cfg: ListenerConfig,
    snapshot: Arc<ArcSwap<Snapshot>>,
    hints: Arc<RouteHints>,
    conns: Arc<ConnTracker>,
    resolvers: Arc<Resolvers>,
    limiter: Arc<RateLimiter>,
    src_limiter: Arc<SourceLimiter>,
    limits: Arc<GlobalLimits>,
    geo: Option<Arc<GeoDb>>,
    sniffers: Arc<Sniffers>,
    worker_id: usize,
    socket: std::net::UdpSocket,
    shutdown: &mut watch::Receiver<bool>,
    handoff: &mut watch::Receiver<Option<crate::listeners::Handoff>>,
) -> Result<(), ListenerError> {
    let mode = udp_mode(&cfg);
    let sock = Arc::new(UdpSocket::from_std(socket)?);
    crate::sniff::warn_if_missing(&cfg.name, &cfg.sniffers, &sniffers);
    tracing::info!(
        listener = %cfg.name,
        worker = worker_id,
        bind = %cfg.bind,
        prefix = ?cfg.prefix,
        mode = ?mode,
        "udp listener started"
    );

    let cfg = Arc::new(cfg);
    let mut sessions: HashMap<SessionKey, Session> = HashMap::new();
    let mut pending: HashMap<SessionKey, Pending> = HashMap::new();
    let mut pending_bytes = 0usize;
    // One task per pending session; dropping the set (listener exit) aborts them.
    let mut resolving: JoinSet<(SessionKey, Result<Routed, &'static str>)> = JoinSet::new();
    let mut rbatch = RecvBatch::new();
    let mut wheel = IdleWheel::new();
    let mut wheel_tick = interval(WHEEL_TICK);
    wheel_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    // Resolve the per-batch counter once: a registry lookup plus a `String`
    // clone per received batch is pure overhead on the hot path.
    let packets_c2s = metrics::counter!(m::PACKETS, "listener" => cfg.name.clone(), "dir" => "c2s");

    // Once set (by the shutdown signal), no new sessions are opened; the task
    // keeps pumping existing sessions until they idle out, then returns. The
    // grace period is enforced by the caller aborting the task.
    let mut draining = false;
    // Set once the socket has left the `SO_REUSEPORT` hash (or the hand-off
    // channel closed), so the branch below fires at most once.
    let mut handed_off = false;

    loop {
        if draining && sessions.is_empty() && pending.is_empty() {
            tracing::info!(listener = %cfg.name, worker = worker_id, "udp listener drained");
            return Ok(());
        }
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() && !draining {
                    draining = true;
                    tracing::info!(
                        listener = %cfg.name, worker = worker_id,
                        sessions = sessions.len(), "udp listener draining"
                    );
                }
            }
            changed = handoff.changed(), if !handed_off => {
                handed_off = true;
                let successor = handoff.borrow_and_update().clone();
                let takes_over = changed.is_ok()
                    && successor.is_some_and(|binds| {
                        binds.iter().any(|b| crate::listeners::overlaps(cfg.bind, *b))
                    });
                if takes_over {
                    // A replacement group owns this port now and the kernel
                    // hashes every flow to it once this socket is closed. The
                    // sessions here could only answer a client whose datagrams
                    // now reach the new group (which opens a fresh session for
                    // it), so end them with the socket instead of draining
                    // forever behind a chatty backend. Closing the socket (it
                    // drops on return, with the sessions' reply pumps) is the
                    // only way to leave the `SO_REUSEPORT` hash: a connected
                    // wildcard socket would change its source address.
                    let ended = sessions.len();
                    if ended > 0 {
                        metrics::gauge!(m::ACTIVE_UDP_SESSIONS, "listener" => cfg.name.clone())
                            .decrement(ended as f64);
                    }
                    tracing::info!(
                        listener = %cfg.name, worker = worker_id, sessions = ended,
                        "udp listener replaced: socket closed, its sessions end and re-open on the new group"
                    );
                    // Wait for the pumps to drop their socket clones, so the
                    // port is free of this worker when the reload moves on.
                    for (_, session) in sessions.drain() {
                        session.stop().await;
                    }
                    return Ok(());
                }
            }
            _ = wheel_tick.tick() => {
                let evicted = wheel.tick(&cfg.name, mono_ms(), &mut sessions);
                if evicted > 0 {
                    metrics::gauge!(m::ACTIVE_UDP_SESSIONS, "listener" => cfg.name.clone())
                        .decrement(evicted as f64);
                }
            }
            Some(done) = resolving.join_next(), if !resolving.is_empty() => {
                let (key, routed) = match done {
                    Ok(d) => d,
                    Err(e) => {
                        // A resolver task panicked: its key is lost, so release
                        // every pending slot rather than leak them.
                        tracing::error!(listener = %cfg.name, error = %e, "udp resolve task failed");
                        pending.clear();
                        pending_bytes = 0;
                        continue;
                    }
                };
                let Some(p) = pending.remove(&key) else { continue };
                let dropped = p.packets.len() as u64;
                pending_bytes -= p.packets.iter().map(Vec::len).sum::<usize>();
                let reason = if draining {
                    Err("draining")
                } else {
                    routed
                };
                let session = match reason {
                    Ok(routed) => {
                        open_session(
                            &cfg, &snapshot, &conns, &sock, p.src_guard,
                            p.limit_guard, key.0, key.1, routed, &p.packets[0],
                        ).await
                    }
                    Err(r) => Err(r),
                };
                match session {
                    Ok(session) => {
                        for extra in &p.packets[1..] {
                            if let Err(e) = session.upstream.send(extra).await {
                                note_port_unreachable(&cfg.name, &session.health, &e);
                                metrics::counter!(
                                    m::DATAGRAMS_DROPPED,
                                    "listener" => cfg.name.clone(), "reason" => "upstream_send",
                                ).increment(1);
                            }
                        }
                        let now = mono_ms();
                        wheel.schedule(key, session.id, now.saturating_add(session.idle_ms), now);
                        sessions.insert(key, session);
                        metrics::gauge!(m::ACTIVE_UDP_SESSIONS, "listener" => cfg.name.clone())
                            .increment(1.0);
                    }
                    Err(reason) => {
                        metrics::counter!(
                            m::DATAGRAMS_DROPPED,
                            "listener" => cfg.name.clone(), "reason" => reason,
                        ).increment(dropped);
                    }
                }
            }
            recv = rbatch.recv(&sock, mode) => {
                let count = match recv {
                    Ok(c) => c,
                    Err(e) => {
                        tracing::warn!(listener = %cfg.name, error = %e, "udp recv failed");
                        continue;
                    }
                };
                if count > 0 {
                    packets_c2s.increment(count as u64);
                }
                // One `recvmmsg` (Linux) pulled up to `RECV_BATCH` datagrams;
                // route / forward each. `continue` skips to the next datagram.
                let mut run_end = 0;
                for i in 0..count {
                    // Already forwarded as part of the previous session's run.
                    if i < run_end {
                        continue;
                    }
                    let (data, client, dst) = rbatch.at(i);

                    // Prefix mode: drop datagrams to a destination outside the
                    // prefix (and any datagram we somehow got no destination for).
                    if let Some(prefix) = &cfg.prefix {
                        match dst {
                            Some(d) if prefix.contains(d.ip()) => {}
                            _ => {
                                metrics::counter!(
                                    m::DATAGRAMS_DROPPED,
                                    "listener" => cfg.name.clone(), "reason" => "outside_prefix",
                                ).increment(1);
                                continue;
                            }
                        }
                    }

                    let key: SessionKey = (client, dst);

                    // Existing session: forward and refresh liveness. The
                    // datagrams after this one from the same (client, dst)
                    // would take this very branch, so the whole run goes out
                    // in one `sendmmsg`.
                    if let Some(s) = sessions.get(&key) {
                        if s.dead.load(Ordering::Relaxed) {
                            // The reply pump is gone (#168): this session can
                            // no longer answer. Drop it and open a fresh one
                            // (re-picking a backend) from this datagram.
                            tracing::debug!(
                                listener = %cfg.name, %client, backend = %s.backend,
                                "udp session replaced: reply pump ended"
                            );
                            sessions.remove(&key);
                            metrics::gauge!(m::ACTIVE_UDP_SESSIONS, "listener" => cfg.name.clone())
                                .decrement(1.0);
                        } else {
                        s.last_ms.store(mono_ms(), Ordering::Relaxed);
                        let up = s.upstream.clone();
                        let mut end = i + 1;
                        while end < count && rbatch.same_flow(end, client, dst) {
                            end += 1;
                        }
                        run_end = end;
                        let mut run = [&[][..]; RECV_BATCH];
                        for (slot, j) in run.iter_mut().zip(i..end) {
                            *slot = rbatch.at(j).0;
                        }
                        forward_run(&up, &run[..end - i], &cfg.name, client, &s.health).await;
                        continue;
                        }
                    }

                    // Route still resolving: buffer behind the first datagram.
                    if let Some(p) = pending.get_mut(&key) {
                        if p.packets.len() < PENDING_PACKETS
                            && pending_bytes + data.len() <= PENDING_BYTES_MAX
                        {
                            pending_bytes += data.len();
                            p.packets.push(data.to_vec());
                        } else {
                            metrics::counter!(
                                m::DATAGRAMS_DROPPED,
                                "listener" => cfg.name.clone(), "reason" => "pending_full",
                            ).increment(1);
                        }
                        continue;
                    }

                    // Filter chain (phase 7): a new session from a denied source
                    // IP is dropped before session allocation. Established
                    // sessions keep their steady-state path scan-free.
                    let client_ip = client.ip().to_canonical();
                    if on(ACL) && !cfg.acl.permits(client_ip) {
                        metrics::counter!(
                            m::FILTER_BLOCKED,
                            "listener" => cfg.name.clone(), "filter" => "acl",
                        ).increment(1);
                        continue;
                    }
                    if let Some(geo_acl) = cfg.geo.as_ref().filter(|_| on(GEO)) {
                        let admitted = geo
                            .as_deref()
                            .map(|db| geo_acl.permits(db.country_code(client_ip)))
                            .unwrap_or(false); // fail closed if the DB did not load
                        if !admitted {
                            metrics::counter!(
                                m::FILTER_BLOCKED,
                                "listener" => cfg.name.clone(), "filter" => "geo",
                            ).increment(1);
                            continue;
                        }
                    }
                    if let Some(which) = limiter.permit(client_ip) {
                        metrics::counter!(
                            m::FILTER_BLOCKED,
                            "listener" => cfg.name.clone(), "filter" => which,
                        ).increment(1);
                        continue;
                    }

                    // New session — refused once draining.
                    if draining {
                        metrics::counter!(
                            m::DATAGRAMS_DROPPED,
                            "listener" => cfg.name.clone(), "reason" => "draining",
                        ).increment(1);
                        continue;
                    }
                    // Per-source concurrent cap (per listener).
                    let src_guard = match src_limiter.acquire(client_ip) {
                        Ok(g) => g,
                        Err(which) => {
                            metrics::counter!(
                                m::FILTER_BLOCKED,
                                "listener" => cfg.name.clone(), "filter" => which,
                            ).increment(1);
                            continue;
                        }
                    };
                    // Global caps (process-wide): refuse before allocating.
                    let limit_guard = match limits.acquire_udp() {
                        Ok(g) => g,
                        Err(which) => {
                            metrics::counter!(
                                m::FILTER_BLOCKED,
                                "listener" => cfg.name.clone(), "filter" => which,
                            ).increment(1);
                            continue;
                        }
                    };
                    let local = local_addr(&cfg, &sock, dst);
                    // A listener with sniffers routes its new sessions off the receive loop:
                    // a loaded module can run for its whole call budget, and that must not
                    // hold up the other sessions on this worker. The same pending table
                    // (and so the same caps) bounds how many such calls run at once.
                    if sniffing(&cfg) {
                        if pending.len() >= PENDING_MAX
                            || pending_bytes + data.len() > PENDING_BYTES_MAX
                        {
                            metrics::counter!(
                                m::DATAGRAMS_DROPPED,
                                "listener" => cfg.name.clone(), "reason" => "pending_full",
                            ).increment(1);
                            continue;
                        }
                        pending_bytes += data.len();
                        let first = data.to_vec();
                        pending.insert(key, Pending {
                            packets: vec![first.clone()],
                            src_guard,
                            limit_guard,
                        });
                        let (cfg, snapshot, hints, sniffers, resolvers) = (
                            cfg.clone(), snapshot.clone(), hints.clone(), sniffers.clone(),
                            resolvers.clone(),
                        );
                        resolving.spawn(async move {
                            let routed = route_sniffed(
                                &cfg, &snapshot, &hints, &sniffers, &resolvers, client, local, &first,
                            ).await;
                            (key, routed)
                        });
                        continue;
                    }
                    let routed = match prepare_route(&cfg, &snapshot, &hints, &sniffers, client, local, data) {
                        Ok(Prepared::Routed(r)) => r,
                        Ok(Prepared::Resolve(hit)) => {
                            // Resolve off the receive loop so a slow resolver
                            // never stalls the other sessions on this worker.
                            if pending.len() >= PENDING_MAX
                                || pending_bytes + data.len() > PENDING_BYTES_MAX
                            {
                                metrics::counter!(
                                    m::DATAGRAMS_DROPPED,
                                    "listener" => cfg.name.clone(), "reason" => "pending_full",
                                ).increment(1);
                                continue;
                            }
                            pending_bytes += data.len();
                            let first = data.to_vec();
                            pending.insert(key, Pending {
                                packets: vec![first.clone()],
                                src_guard,
                                limit_guard,
                            });
                            let (cfg, resolvers) = (cfg.clone(), resolvers.clone());
                            resolving.spawn(async move {
                                let routed = resolve_pending(
                                    &cfg, &resolvers, client, local, &first, hit.as_ref(),
                                ).await;
                                (key, routed.ok_or("no_route"))
                            });
                            continue;
                        }
                        Err(reason) => {
                            metrics::counter!(
                                m::DATAGRAMS_DROPPED,
                                "listener" => cfg.name.clone(), "reason" => reason,
                            ).increment(1);
                            continue;
                        }
                    };
                    match open_session(&cfg, &snapshot, &conns, &sock, src_guard, limit_guard, client, dst, routed, data).await {
                        Ok(session) => {
                            let now = mono_ms();
                            wheel.schedule(key, session.id, now.saturating_add(session.idle_ms), now);
                            sessions.insert(key, session);
                            metrics::gauge!(m::ACTIVE_UDP_SESSIONS, "listener" => cfg.name.clone())
                                .increment(1.0);
                        }
                        Err(reason) => {
                            metrics::counter!(
                                m::DATAGRAMS_DROPPED,
                                "listener" => cfg.name.clone(), "reason" => reason,
                            ).increment(1);
                        }
                    }
                }
            }
        }
    }
}

/// `recvmsg` with a control message yielding the real destination address the
/// client sent to (`IP_PKTINFO` — dest IP, listener port — for prefix;
/// `IP_ORIGDSTADDR` — full dest `ip:port` — for transparent). The Linux ingress
/// path uses `recvmmsg` in [`RecvBatch`]; this is the non-Linux fallback and the
/// shared cmsg-parsing reference.
#[cfg_attr(target_os = "linux", allow(dead_code))]
fn recvmsg_dst(
    sock: &UdpSocket,
    buf: &mut [u8],
    listen_port: u16,
) -> io::Result<(usize, SocketAddr, Option<SocketAddr>)> {
    use nix::sys::socket::{recvmsg, ControlMessageOwned, MsgFlags, SockaddrStorage};

    let mut iov = [IoSliceMut::new(buf)];
    let mut cmsg = nix::cmsg_space!(nix::libc::in6_pktinfo, nix::libc::sockaddr_in6);
    let msg = recvmsg::<SockaddrStorage>(
        sock.as_raw_fd(),
        &mut iov,
        Some(&mut cmsg),
        MsgFlags::empty(),
    )
    .map_err(io::Error::from)?;

    let client = msg
        .address
        .and_then(sockaddr_to_std)
        .ok_or_else(|| io::Error::other("recvmsg returned no source address"))?;

    let mut dst = None;
    for cm in msg.cmsgs().map_err(io::Error::from)? {
        match cm {
            // Prefix mode: destination IP only; the port is the listener's.
            ControlMessageOwned::Ipv4PacketInfo(pi) => {
                let ip = Ipv4Addr::from(pi.ipi_addr.s_addr.to_ne_bytes());
                dst = Some(SocketAddr::new(IpAddr::V4(ip), listen_port));
            }
            ControlMessageOwned::Ipv6PacketInfo(pi) => {
                let ip = Ipv6Addr::from(pi.ipi6_addr.s6_addr);
                dst = Some(SocketAddr::new(IpAddr::V6(ip), listen_port));
            }
            // Transparent mode: the original destination `ip:port`.
            ControlMessageOwned::Ipv4OrigDstAddr(a) => {
                let ip = Ipv4Addr::from(a.sin_addr.s_addr.to_ne_bytes());
                dst = Some(SocketAddr::new(IpAddr::V4(ip), u16::from_be(a.sin_port)));
            }
            ControlMessageOwned::Ipv6OrigDstAddr(a) => {
                let ip = Ipv6Addr::from(a.sin6_addr.s6_addr);
                dst = Some(SocketAddr::new(IpAddr::V6(ip), u16::from_be(a.sin6_port)));
            }
            _ => {}
        }
    }
    Ok((msg.bytes, client, dst))
}

fn sockaddr_to_std(a: nix::sys::socket::SockaddrStorage) -> Option<SocketAddr> {
    use std::net::{SocketAddrV4, SocketAddrV6};
    if let Some(v4) = a.as_sockaddr_in() {
        return Some(SocketAddr::V4(SocketAddrV4::new(v4.ip(), v4.port())));
    }
    if let Some(v6) = a.as_sockaddr_in6() {
        return Some(SocketAddr::V6(SocketAddrV6::new(
            v6.ip(),
            v6.port(),
            v6.flowinfo(),
            v6.scope_id(),
        )));
    }
    None
}

/// Max datagrams pulled from the listen socket in one `recvmmsg` (Linux).
const RECV_BATCH: usize = 16;

/// One received datagram's metadata (the payload stays in [`RecvBatch`]'s buffers).
struct Datagram {
    len: usize,
    client: SocketAddr,
    /// Real destination from the pktinfo / origdst cmsg (prefix / transparent).
    dst: Option<SocketAddr>,
}

/// Reusable receive buffers for the listen socket's ingress path.
///
/// On Linux one [`RecvBatch::recv`] pulls up to [`RECV_BATCH`] datagrams with a
/// single `recvmmsg(2)` — the per-datagram routing / forwarding work then runs
/// over the batch, amortising the receive syscall. Elsewhere it degrades to one
/// `recvmsg` per call. Either way the caller reads payload `i` via
/// [`RecvBatch::at`].
struct RecvBatch {
    bufs: Vec<Vec<u8>>,
    meta: Vec<Datagram>,
}

impl RecvBatch {
    fn new() -> Self {
        let cap = if cfg!(target_os = "linux") {
            RECV_BATCH
        } else {
            1
        };
        Self {
            bufs: (0..cap).map(|_| vec![0u8; MAX_DATAGRAM]).collect(),
            meta: Vec::with_capacity(cap),
        }
    }

    /// Payload and addressing of the `i`-th datagram from the last `recv`.
    fn at(&self, i: usize) -> (&[u8], SocketAddr, Option<SocketAddr>) {
        let d = &self.meta[i];
        (&self.bufs[i][..d.len], d.client, d.dst)
    }

    /// Whether datagram `i` is from `client` to `dst`, i.e. belongs to the same
    /// session as a datagram with that key.
    fn same_flow(&self, i: usize, client: SocketAddr, dst: Option<SocketAddr>) -> bool {
        let d = &self.meta[i];
        d.client == client && d.dst == dst
    }

    /// Await readability and receive a batch; returns how many datagrams landed.
    async fn recv(&mut self, sock: &UdpSocket, mode: UdpMode) -> io::Result<usize> {
        let port = if mode == UdpMode::Plain {
            0
        } else {
            sock.local_addr()?.port()
        };
        loop {
            sock.readable().await?;
            match sock.try_io(Interest::READABLE, || self.recv_now(sock, mode, port)) {
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                Err(e) => return Err(e),
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn recv_now(&mut self, sock: &UdpSocket, mode: UdpMode, port: u16) -> io::Result<usize> {
        self.meta.clear();
        let (len, client, dst) = if mode == UdpMode::Plain {
            let (n, from) = sock.try_recv_from(&mut self.bufs[0])?;
            (n, from, None)
        } else {
            recvmsg_dst(sock, &mut self.bufs[0], port)?
        };
        self.meta.push(Datagram { len, client, dst });
        Ok(1)
    }

    #[cfg(target_os = "linux")]
    fn recv_now(&mut self, sock: &UdpSocket, mode: UdpMode, port: u16) -> io::Result<usize> {
        use nix::sys::socket::{recvmmsg, MsgFlags, MultiHeaders, SockaddrStorage};

        let Self { bufs, meta } = self;
        meta.clear();
        let want_cmsg = mode != UdpMode::Plain;
        let cmsg =
            want_cmsg.then(|| nix::cmsg_space!(nix::libc::in6_pktinfo, nix::libc::sockaddr_in6));
        // A fresh header set per call: `recvmmsg` does not reset `msg_namelen` /
        // `msg_controllen` between calls, so a reused set would truncate an
        // address / cmsg after the first differing datagram.
        let mut headers = MultiHeaders::<SockaddrStorage>::preallocate(bufs.len(), cmsg);
        let mut bufs_it = bufs.iter_mut();
        let mut iovs: [[IoSliceMut<'_>; 1]; RECV_BATCH] = std::array::from_fn(|_| {
            let buf = bufs_it.next().expect("RECV_BATCH buffers on Linux");
            [IoSliceMut::new(buf.as_mut_slice())]
        });

        let results = recvmmsg(
            sock.as_raw_fd(),
            &mut headers,
            iovs.iter_mut(),
            MsgFlags::MSG_DONTWAIT,
            None::<nix::sys::time::TimeSpec>,
        )
        .map_err(io::Error::from)?;

        for msg in results {
            // No source address: drop this slot.
            let Some(client) = msg.address.and_then(sockaddr_to_std) else {
                continue;
            };
            let mut dst = None;
            if want_cmsg {
                for cm in msg.cmsgs().map_err(io::Error::from)? {
                    if let Some(d) = dst_from_cmsg(cm, port) {
                        dst = Some(d);
                    }
                }
            }
            meta.push(Datagram {
                len: msg.bytes,
                client,
                dst,
            });
        }
        Ok(meta.len())
    }
}

/// Turn a pktinfo / origdst control message into the destination `SocketAddr`.
/// `listen_port` fills the port for `IP_PKTINFO` (which carries only the IP).
#[cfg(target_os = "linux")]
#[allow(clippy::needless_pass_by_value)] // `ControlMessageOwned` is consumed by value everywhere else it is matched
fn dst_from_cmsg(
    cm: nix::sys::socket::ControlMessageOwned,
    listen_port: u16,
) -> Option<SocketAddr> {
    use nix::sys::socket::ControlMessageOwned as C;
    match cm {
        C::Ipv4PacketInfo(pi) => {
            let ip = Ipv4Addr::from(pi.ipi_addr.s_addr.to_ne_bytes());
            Some(SocketAddr::new(IpAddr::V4(ip), listen_port))
        }
        C::Ipv6PacketInfo(pi) => {
            let ip = Ipv6Addr::from(pi.ipi6_addr.s6_addr);
            Some(SocketAddr::new(IpAddr::V6(ip), listen_port))
        }
        C::Ipv4OrigDstAddr(a) => {
            let ip = Ipv4Addr::from(a.sin_addr.s_addr.to_ne_bytes());
            Some(SocketAddr::new(IpAddr::V4(ip), u16::from_be(a.sin_port)))
        }
        C::Ipv6OrigDstAddr(a) => {
            let ip = Ipv6Addr::from(a.sin6_addr.s6_addr);
            Some(SocketAddr::new(IpAddr::V6(ip), u16::from_be(a.sin6_port)))
        }
        _ => None,
    }
}

/// Number of 1-second slots in [`IdleWheel`]. A session whose idle timeout
/// exceeds this span is simply re-checked every `WHEEL_SLOTS` seconds until it
/// actually expires.
const WHEEL_SLOTS: usize = 512;

/// A single-level timing wheel for UDP session idle expiry, replacing an
/// O(sessions) `retain` scan every second with O(slot) work.
///
/// Each session is filed in the slot for the second its idle deadline falls in.
/// A tick advances the hand one slot and drains it: an entry whose session's
/// live `last_ms` shows it is genuinely idle is evicted; one that a datagram
/// refreshed (or whose `idle_ms` outran the wheel span) is re-filed at its new
/// deadline. The per-datagram hot path is untouched — it still only bumps the
/// atomic `last_ms`. Exactly one wheel entry exists per live session.
struct IdleWheel {
    slots: Vec<Vec<(SessionKey, u64)>>,
    hand: usize,
}

impl IdleWheel {
    fn new() -> Self {
        Self {
            slots: (0..WHEEL_SLOTS).map(|_| Vec::new()).collect(),
            hand: 0,
        }
    }

    /// File `key` in the slot for `deadline_ms`, at least one slot ahead so it is
    /// never processed on the current tick.
    fn schedule(&mut self, key: SessionKey, id: u64, deadline_ms: u64, now: u64) {
        let secs_ahead = (deadline_ms.saturating_sub(now) / 1000) as usize;
        let ahead = secs_ahead.clamp(1, WHEEL_SLOTS - 1);
        let slot = (self.hand + ahead) % WHEEL_SLOTS;
        self.slots[slot].push((key, id));
    }

    /// Advance one slot; evict genuinely-idle sessions, re-file the rest. Returns
    /// the number evicted (for the `ACTIVE_UDP_SESSIONS` gauge).
    fn tick(
        &mut self,
        listener: &str,
        now: u64,
        sessions: &mut HashMap<SessionKey, Session>,
    ) -> usize {
        self.hand = (self.hand + 1) % WHEEL_SLOTS;
        let due = std::mem::take(&mut self.slots[self.hand]);
        let mut evicted = 0;
        for (key, id) in due {
            let Some(s) = sessions.get(&key).filter(|s| s.id == id) else {
                continue; // session already gone, or replaced under the same key
            };
            let deadline = s.last_ms.load(Ordering::Relaxed).saturating_add(s.idle_ms);
            if now >= deadline {
                tracing::debug!(
                    listener = %listener, client = %key.0, backend = %s.backend,
                    "udp session idle-evicted"
                );
                sessions.remove(&key);
                evicted += 1;
            } else {
                self.schedule(key, id, deadline, now);
            }
        }
        evicted
    }
}

/// Outcome of the synchronous half of routing a new session.
enum Prepared {
    /// Route known without any await (hint, or the first matching route is a
    /// static pool).
    Routed(Routed),
    /// The first matching route is an external resolver: the call must run off
    /// the receive loop. Carries the sniffer hit for the resolve request.
    Resolve(Option<(String, RouteHint)>),
}

/// The destination address this datagram was sent to (for a plain listener, the
/// bound address).
fn local_addr(cfg: &ListenerConfig, down: &UdpSocket, dst: Option<SocketAddr>) -> SocketAddr {
    dst.unwrap_or_else(|| down.local_addr().unwrap_or(cfg.bind))
}

/// Everything that decides a new session's route without awaiting: sniffer,
/// first-packet gate, push-resolver hint, and the route walk up to its first
/// match. Never touches the network, so it is safe on the receive loop. On
/// failure returns the `wayhouse_datagrams_dropped_total` `reason` label.
fn prepare_route(
    cfg: &ListenerConfig,
    snapshot: &Arc<ArcSwap<Snapshot>>,
    hints: &Arc<RouteHints>,
    sniffers: &Arc<Sniffers>,
    client: SocketAddr,
    local: SocketAddr,
    first: &[u8],
) -> Result<Prepared, &'static str> {
    let hit =
        crate::sniff::sniff_first(&cfg.sniffers, sniffers, first).map(|(n, h)| (n.to_string(), h));
    route_with_hit(cfg, snapshot, hints, client, local, first, hit)
}

/// Whether new sessions on this listener run a sniffer (the listener names one and the
/// feature is on).
fn sniffing(cfg: &ListenerConfig) -> bool {
    !cfg.sniffers.is_empty() && crate::flags::on(wayhouse_config::features::SNIFFERS)
}

/// [`prepare_route`] for a listener with sniffers: the sniffer runs on the blocking pool,
/// then the route walk, then the resolver call if the first match is one. Runs in a task,
/// never on the receive loop. On failure returns the `reason` label to record.
#[allow(clippy::too_many_arguments)]
async fn route_sniffed(
    cfg: &ListenerConfig,
    snapshot: &Arc<ArcSwap<Snapshot>>,
    hints: &Arc<RouteHints>,
    sniffers: &Arc<Sniffers>,
    resolvers: &Resolvers,
    client: SocketAddr,
    local: SocketAddr,
    first: &[u8],
) -> Result<Routed, &'static str> {
    let hit = crate::sniff::sniff_first_blocking(&cfg.sniffers, sniffers, first)
        .await
        .map_err(|crate::sniff::SnifferFailed| "sniffer_error")?;
    match route_with_hit(cfg, snapshot, hints, client, local, first, hit)? {
        Prepared::Routed(r) => Ok(r),
        Prepared::Resolve(hit) => {
            resolve_pending(cfg, resolvers, client, local, first, hit.as_ref())
                .await
                .ok_or("no_route")
        }
    }
}

/// The part of routing a new session that comes after the sniffer: the reject, the
/// first-packet gate, the push-resolver hint and the route walk up to its first match.
fn route_with_hit(
    cfg: &ListenerConfig,
    snapshot: &Arc<ArcSwap<Snapshot>>,
    hints: &Arc<RouteHints>,
    client: SocketAddr,
    local: SocketAddr,
    first: &[u8],
    hit: Option<(String, RouteHint)>,
) -> Result<Prepared, &'static str> {
    let snap = snapshot.load_full();
    let mctx = wayhouse_config::MatchContext {
        src: crate::util::canonical_addr(client),
        local,
        first_bytes: first,
        sniff: hit.as_ref().map(|(n, h)| (n.as_str(), h)),
    };

    // A sniffer that positively rejects drops the datagram outright — no
    // session, no reply (amplifier-safe). Before the gate / push-resolver hint:
    // a content-based reject outranks a spoofable src_ip hint.
    if hit.as_ref().is_some_and(|(_, h)| h.reject) {
        return Err("sniffer_reject");
    }

    // First-packet gate (phase 7): no session unless the first datagram is
    // positively recognised. Applies before the push-resolver hint — a src_ip
    // hint must not let a spoofed flood past.
    if cfg.first_packet_gate && !cfg.first_packet_recognised(&mctx) {
        return Err("first_packet_gate");
    }

    let hinted = cfg
        .route_hint
        .then(|| hints.lookup(client.ip().to_canonical()))
        .flatten()
        .filter(|p| snap.pool(p).is_some());
    if let Some(p) = hinted {
        metrics::counter!(m::ROUTE_HINTS_APPLIED, "listener" => cfg.name.clone()).increment(1);
        return Ok(Prepared::Routed(Routed::Pool(p)));
    }
    // The walk ends at the first matching `Pool` and only reaches the next route
    // after a resolver call, so the first match alone says whether to await.
    let first_action = cfg.matching_routes(&mctx).next().map(|r| r.action.clone());
    match first_action {
        None => Err("no_route"),
        Some(Action::Pool(p)) => Ok(Prepared::Routed(Routed::Pool(p))),
        Some(Action::Resolver(_)) => Ok(Prepared::Resolve(hit)),
    }
}

/// Run the full route walk, including the external resolver call. Called from a
/// spawned task, never from the receive loop.
async fn resolve_pending(
    cfg: &ListenerConfig,
    resolvers: &Resolvers,
    client: SocketAddr,
    local: SocketAddr,
    first: &[u8],
    hit: Option<&(String, RouteHint)>,
) -> Option<Routed> {
    let mctx = wayhouse_config::MatchContext {
        src: crate::util::canonical_addr(client),
        local,
        first_bytes: first,
        sniff: hit.map(|(n, h)| (n.as_str(), h)),
    };
    resolve_route(cfg, resolvers, &mctx, first).await
}

/// Pick a backend (affinity comes from the pool's balancer), bind the upstream
/// socket, send the first datagram, and spawn the reply pump, for an
/// already-routed session. On failure returns the `wayhouse_datagrams_dropped_total`
/// `reason` label to record.
#[allow(clippy::too_many_arguments)]
async fn open_session(
    cfg: &ListenerConfig,
    snapshot: &Arc<ArcSwap<Snapshot>>,
    conns: &Arc<ConnTracker>,
    down: &Arc<UdpSocket>,
    src_guard: SourceGuard,
    limit_guard: LimitGuard,
    client: SocketAddr,
    dst: Option<SocketAddr>,
    routed: Routed,
    first: &[u8],
) -> Result<Session, &'static str> {
    let snap = snapshot.load_full();
    let local = local_addr(cfg, down, dst);
    // Policy (affinity, the admin `/sessions` peer) sees plain IPv4 for a client of a
    // dual-stack `[::]` socket, as on TCP; `client` itself stays raw for the
    // transparent bind and replies. The PROXY header canonicalises on its own.
    let policy_client = crate::util::canonical_addr(client);

    // Resolve the route to a concrete backend address, plus (for a pool) a
    // `BackendGuard` holding the session slot. A `target` has neither pool nor
    // guard: no health check, no cap.
    let (backend, guard, idle_ms, proxy_protocol, pool_label) = match routed {
        Routed::Target {
            addr,
            proxy_protocol,
            // no connect(2) handshake on a UDP upstream socket
            connect_timeout: _,
            idle_timeout,
        } => (
            addr,
            None,
            u64::try_from(idle_timeout.as_millis()).unwrap_or(u64::MAX),
            proxy_protocol,
            "(resolver target)".to_string(),
        ),
        Routed::Pool(name) => {
            let pool = snap.pool(&name).ok_or("no_route")?;
            let g = pool.acquire_for(Some(policy_client)).map_err(|e| {
                tracing::warn!(listener = %cfg.name, %client, error = %e, "no backend for udp session");
                "no_backend"
            })?;
            let addr = g.addr();
            (
                addr,
                Some(g),
                u64::try_from(pool.idle_timeout.as_millis()).unwrap_or(u64::MAX),
                pool.proxy_protocol,
                name,
            )
        }
    };

    // Transparent mode: bind the real client address as the upstream source so
    // the backend sees the client IP.
    let up_src = cfg.transparent.then_some(client);
    let upstream = match connect_upstream(backend, up_src).await {
        Ok(u) => Arc::new(u),
        Err(e) => {
            // A local shortage or a source we cannot bind is ours, not the backend's.
            if let Some(g) = guard
                .as_ref()
                .filter(|_| !is_proxy_side_error(&e, cfg.transparent))
            {
                g.observe(false);
            }
            tracing::warn!(
                listener = %cfg.name, %backend, error = %e, "udp upstream socket failed"
            );
            return Err("upstream_bind");
        }
    };

    // Transparent mode: replies must appear to come from the address the client
    // originally addressed — send them from an `IP_TRANSPARENT` socket bound to
    // that `ip:port` rather than from the shared listen socket.
    let reply_sock = match (cfg.transparent, dst) {
        (true, Some(orig)) => match bind_transparent_udp(orig) {
            Ok(s) => Some(Arc::new(UdpSocket::from_std(s).map_err(|e| {
                tracing::warn!(listener = %cfg.name, %orig, error = %e, "udp reply socket failed");
                "reply_bind"
            })?)),
            Err(e) => {
                // A local socket we could not bind says nothing about the backend.
                tracing::warn!(listener = %cfg.name, %orig, error = %e, "udp reply socket failed");
                return Err("reply_bind");
            }
        },
        _ => None,
    };
    // v2-udp: the PROXY header is prepended to the first datagram only; every
    // later datagram of the session goes out untouched. Only `v2-udp` applies on
    // a UDP listener (config validation rejects v1/v2 here).
    let first_out: std::borrow::Cow<[u8]> =
        if proxy_protocol == wayhouse_config::ProxyProtocol::V2Udp {
            let mut hdr = crate::proxy_protocol::header(proxy_protocol, client, local);
            hdr.extend_from_slice(first);
            metrics::counter!(
                m::PROXY_PROTOCOL_HEADERS,
                "pool" => pool_label.clone(),
                "version" => proxy_protocol.label(),
            )
            .increment(1);
            std::borrow::Cow::Owned(hdr)
        } else {
            std::borrow::Cow::Borrowed(first)
        };
    // A connected UDP send succeeds locally whether or not anything listens on
    // the far side, so success proves nothing: the first reply (see
    // `spawn_reply`) is the passive success.
    if let Err(e) = upstream.send(&first_out).await {
        if let Some(g) = guard
            .as_ref()
            .filter(|_| !is_proxy_side_error(&e, cfg.transparent))
        {
            g.observe(false);
        }
        tracing::warn!(listener = %cfg.name, %backend, error = %e, "udp first datagram failed");
        return Err("upstream_send");
    }

    let health = guard.as_ref().map(super::pool::BackendGuard::backend);
    let last_ms = Arc::new(AtomicU64::new(mono_ms()));
    let dead = Arc::new(AtomicBool::new(false));
    let reply_task = spawn_reply(
        cfg.name.clone(),
        down.clone(),
        reply_sock.clone(),
        upstream.clone(),
        health.clone(),
        client,
        // Prefix mode restores the source IP via a pktinfo cmsg on the shared
        // socket; transparent mode sends from `reply_sock` and needs no cmsg.
        if reply_sock.is_some() {
            None
        } else {
            dst.map(|d| d.ip())
        },
        last_ms.clone(),
        dead.clone(),
    );

    tracing::debug!(listener = %cfg.name, %client, ?dst, %backend, "udp session opened");
    let conn_guard = conns.track(crate::drain::SessionMeta {
        proto: crate::drain::Proto::Udp,
        listener: cfg.name.clone(),
        peer: policy_client,
        local,
    });
    conn_guard.set_target(Some(pool_label.as_str()), backend);
    Ok(Session {
        id: NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed),
        upstream,
        last_ms,
        dead,
        backend,
        idle_ms,
        health,
        _guard: guard,
        _conn_guard: conn_guard,
        _limit_guard: limit_guard,
        _src_guard: src_guard,
        _reply_sock: reply_sock,
        reply_task,
    })
}

async fn connect_upstream(
    backend: SocketAddr,
    source: Option<SocketAddr>,
) -> std::io::Result<UdpSocket> {
    // Transparent mode: bind the real client `ip:port` as the source with
    // `IP_TRANSPARENT` so the backend sees datagrams from the client. A
    // client/backend address-family mismatch falls back to an ordinary bind.
    if let Some(src) = source.filter(|s| s.is_ipv4() == backend.is_ipv4()) {
        let sock = UdpSocket::from_std(crate::net::bind_transparent_udp(src)?)?;
        sock.connect(backend).await?;
        return Ok(sock);
    }
    let bind = if backend.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let sock = UdpSocket::bind(bind).await?;
    sock.connect(backend).await?;
    Ok(sock)
}

/// Feed a passive unhealthy observation when a connected upstream UDP socket
/// reports `ConnectionRefused` (on Linux, the ICMP port-unreachable the backend
/// host sends when nothing is listening). Other errors are ignored, and a
/// resolver `target` has no backend to mark.
fn note_port_unreachable(listener: &str, health: &Option<Arc<Backend>>, err: &io::Error) {
    if err.kind() != io::ErrorKind::ConnectionRefused {
        return;
    }
    if let Some(b) = health {
        if let Some(state) = b.observe(false) {
            tracing::info!(
                listener = %listener, backend = %b.addr, healthy = state,
                "backend health changed (passive, udp port-unreachable)"
            );
        }
    }
}

/// Feed the passive healthy observation for a session's first reply: the
/// backend demonstrably answered. Once per session.
fn note_first_reply(listener: &str, health: &Option<Arc<Backend>>) {
    if let Some(b) = health {
        if let Some(state) = b.observe(true) {
            tracing::info!(
                listener = %listener, backend = %b.addr, healthy = state,
                "backend health changed (passive, udp reply)"
            );
        }
    }
}

/// Source of [`Session::id`].
static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(0);

/// Marks a session dead when its reply pump exits, by whatever path.
struct DeadOnDrop(Arc<AtomicBool>);

impl Drop for DeadOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Pump backend → client until the upstream socket fails for good or the client
/// send fails. An ICMP port-unreachable (`ConnectionRefused`) on the upstream
/// socket is transient (the backend may be restarting): it feeds passive health
/// and the pump keeps going. When the pump does exit it marks the session dead,
/// so the next client datagram replaces it instead of feeding a pump-less
/// session until idle-out.
///
/// - transparent mode: `reply_sock` is the `IP_TRANSPARENT` socket bound to the
///   original destination; replies go out with a plain `send_to`.
/// - prefix mode: `reply_src` is `Some`; the reply is sent from the shared
///   listen socket with that IP as its source (`sendmsg` + pktinfo cmsg).
/// - plain mode: neither is set; a plain `send_to` on the shared socket.
#[allow(clippy::too_many_arguments)]
fn spawn_reply(
    listener: String,
    down: Arc<UdpSocket>,
    reply_sock: Option<Arc<UdpSocket>>,
    up: Arc<UdpSocket>,
    health: Option<Arc<Backend>>,
    client: SocketAddr,
    reply_src: Option<IpAddr>,
    last_ms: Arc<AtomicU64>,
    dead: Arc<AtomicBool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let _dead = DeadOnDrop(dead);
        let out = reply_sock.as_deref().unwrap_or(down.as_ref());
        // Once per session, not per reply packet.
        let packets_s2c =
            metrics::counter!(m::PACKETS, "listener" => listener.clone(), "dir" => "s2c");
        let mut answered = false;
        loop {
            // Receive and forward inside one synchronous section so a single
            // per-thread batch serves every session (#122): a buffer per
            // session cost 64 KiB each and stayed resident after a burst. One
            // `recvmmsg` pulls whatever is queued and one `sendmmsg` hands it to
            // the client (every datagram of a session goes to the same client
            // from the same source, so the batch shares its addressing). The
            // closure goes through `async_io` with `ERROR` interest, as tokio's
            // own `recv` does: an ICMP port-unreachable is a socket error with
            // no data and must wake the pump.
            let relayed = up
                .async_io(Interest::READABLE | Interest::ERROR, || {
                    REPLY_BATCH.with_borrow_mut(|batch| {
                        // Raw recv, not `try_recv`: that re-checks readiness and
                        // would skip the syscall for an error-only wakeup.
                        let n = batch.recv(up.as_raw_fd())?;
                        Ok(relay_batch(out, batch, n, client, reply_src))
                    })
                })
                .await;
            let (sent, result) = match relayed {
                Ok(Relay { sent, rest }) => match rest {
                    Rest::Done => (sent, Ok(())),
                    Rest::Failed(e) => (sent, Err(e)),
                    // Client socket full: the unsent tail was copied out of
                    // the batch, so await writability outside the borrow.
                    Rest::Blocked(tail) => {
                        let mut sent = sent;
                        let mut result = Ok(());
                        for data in tail {
                            match send_reply(out, &data, client, reply_src).await {
                                Ok(_) => sent += 1,
                                Err(e) => {
                                    result = Err(e);
                                    break;
                                }
                            }
                        }
                        (sent, result)
                    }
                },
                Err(e) => {
                    note_port_unreachable(&listener, &health, &e);
                    if e.kind() == io::ErrorKind::ConnectionRefused {
                        continue;
                    }
                    tracing::debug!(%listener, %client, error = %e, "udp upstream recv ended");
                    return;
                }
            };
            last_ms.store(mono_ms(), Ordering::Relaxed);
            if !answered && sent > 0 {
                answered = true;
                note_first_reply(&listener, &health);
            }
            packets_s2c.increment(sent as u64);
            if let Err(e) = result {
                tracing::warn!(%listener, %client, error = %e, "udp reply to client failed");
                return;
            }
        }
    })
}

thread_local! {
    /// Receive batch for the reply pumps of every session on this thread; only
    /// ever borrowed inside a synchronous section, never across an `.await`.
    static REPLY_BATCH: RefCell<ReplyBatch> = RefCell::new(ReplyBatch::new());
}

/// Outcome of relaying one received batch to the client.
struct Relay {
    /// Datagrams already sent.
    sent: usize,
    rest: Rest,
}

enum Rest {
    /// The whole batch went out.
    Done,
    /// The unsent tail, to send once the client socket is writable.
    Blocked(Vec<Vec<u8>>),
    /// Sending to the client failed.
    Failed(io::Error),
}

/// Send the first `n` datagrams of `batch` to `client`, one `sendmmsg` at a time
/// until the batch is out or the socket stops taking datagrams.
fn relay_batch(
    out: &UdpSocket,
    batch: &ReplyBatch,
    n: usize,
    client: SocketAddr,
    src: Option<IpAddr>,
) -> Relay {
    let msgs: [&[u8]; REPLY_BATCH_SIZE] =
        std::array::from_fn(|i| if i < n { batch.at(i) } else { &[] });
    relay_run(&msgs[..n], |rest| {
        out.try_io(Interest::WRITABLE, || {
            send_batch(out.as_raw_fd(), rest, Some(client), src)
        })
    })
}

/// The send loop of [`relay_batch`], with the send call injected so tests can
/// script partial counts and `WouldBlock`. `send` gets the unsent tail and
/// returns how many it took.
fn relay_run(msgs: &[&[u8]], mut send: impl FnMut(&[&[u8]]) -> io::Result<usize>) -> Relay {
    let n = msgs.len();
    let mut sent = 0;
    while sent < n {
        match send(&msgs[sent..]) {
            Ok(k) => sent += k,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                let tail = msgs[sent..].iter().map(|m| m.to_vec()).collect();
                return Relay {
                    sent,
                    rest: Rest::Blocked(tail),
                };
            }
            Err(e) => {
                return Relay {
                    sent,
                    rest: Rest::Failed(e),
                }
            }
        }
    }
    Relay {
        sent,
        rest: Rest::Done,
    }
}

/// Max datagrams a reply pump moves per wakeup.
const REPLY_BATCH_SIZE: usize = 16;

/// Per-thread receive buffers of the reply pumps (`REPLY_BATCH_SIZE` x
/// `MAX_DATAGRAM`, ~1 MiB per worker thread, not per session). Elsewhere than
/// Linux it holds one buffer and degrades to one `recv` per call.
struct ReplyBatch {
    bufs: Vec<Vec<u8>>,
    lens: Vec<usize>,
}

impl ReplyBatch {
    fn new() -> Self {
        let cap = if cfg!(target_os = "linux") {
            REPLY_BATCH_SIZE
        } else {
            1
        };
        Self {
            bufs: (0..cap).map(|_| vec![0u8; MAX_DATAGRAM]).collect(),
            lens: Vec::with_capacity(cap),
        }
    }

    /// Payload of the `i`-th datagram from the last `recv`.
    fn at(&self, i: usize) -> &[u8] {
        &self.bufs[i][..self.lens[i]]
    }

    /// Non-blocking receive on a connected socket; returns how many datagrams
    /// landed (at least one), or the socket error / `WouldBlock`.
    #[cfg(target_os = "linux")]
    fn recv(&mut self, fd: RawFd) -> io::Result<usize> {
        use nix::sys::socket::{recvmmsg, MsgFlags, MultiHeaders};

        let Self { bufs, lens } = self;
        lens.clear();
        let mut bufs_it = bufs.iter_mut();
        // A fresh header set per call, like the ingress side (ADR 18): `recvmmsg`
        // writes `msg_namelen` back even for `MultiHeaders<()>`, and a reused set
        // then fails the next call with EFAULT (pinned by
        // `reply_batch_recv_called_repeatedly_...`). Only the iovecs live on the stack.
        let mut headers = MultiHeaders::<()>::preallocate(REPLY_BATCH_SIZE, None);
        let mut iovs: [[IoSliceMut<'_>; 1]; REPLY_BATCH_SIZE] = std::array::from_fn(|_| {
            let buf = bufs_it.next().expect("REPLY_BATCH_SIZE buffers on Linux");
            [IoSliceMut::new(buf.as_mut_slice())]
        });
        let results = recvmmsg(
            fd,
            &mut headers,
            iovs.iter_mut(),
            MsgFlags::MSG_DONTWAIT,
            None::<nix::sys::time::TimeSpec>,
        )
        .map_err(io::Error::from)?;
        lens.extend(results.map(|m| m.bytes));
        Ok(lens.len())
    }

    #[cfg(not(target_os = "linux"))]
    fn recv(&mut self, fd: RawFd) -> io::Result<usize> {
        self.lens.clear();
        let n = nix::sys::socket::recv(
            fd,
            &mut self.bufs[0],
            nix::sys::socket::MsgFlags::MSG_DONTWAIT,
        )
        .map_err(io::Error::from)?;
        self.lens.push(n);
        Ok(1)
    }
}

/// Send `msgs` in order in as few syscalls as possible and return how many went
/// out (at least one, or the error of the first). Every datagram shares the
/// addressing: `dest` is the peer (`None` on a connected socket) and `src`, when
/// set, is the source address to send from (pktinfo, prefix mode). Linux uses one
/// `sendmmsg(2)`; elsewhere only the first datagram is sent per call and callers
/// loop on the returned count.
fn send_batch(
    fd: RawFd,
    msgs: &[&[u8]],
    dest: Option<SocketAddr>,
    src: Option<IpAddr>,
) -> io::Result<usize> {
    #[cfg(target_os = "linux")]
    if msgs.len() > 1 {
        return sendmmsg_batch(fd, msgs, dest, src);
    }
    send_one(fd, msgs[0], dest, src)?;
    Ok(1)
}

fn send_one(
    fd: RawFd,
    data: &[u8],
    dest: Option<SocketAddr>,
    src: Option<IpAddr>,
) -> io::Result<usize> {
    use nix::sys::socket::{send, sendto, MsgFlags, SockaddrStorage};

    match (dest, src) {
        (Some(dest), Some(src)) => sendmsg_pktinfo(fd, data, dest, src),
        (Some(dest), None) => sendto(fd, data, &SockaddrStorage::from(dest), MsgFlags::empty())
            .map_err(io::Error::from),
        (None, _) => send(fd, data, MsgFlags::empty()).map_err(io::Error::from),
    }
}

/// Datagrams one `sendmmsg` call carries; `send_batch` hands back the count taken,
/// so callers with a longer slice simply loop.
#[cfg(target_os = "linux")]
const SEND_BATCH_MAX: usize = if REPLY_BATCH_SIZE > RECV_BATCH {
    REPLY_BATCH_SIZE
} else {
    RECV_BATCH
};

/// Header sets for `sendmmsg`, one per control-message size. A send overwrites
/// every address and cmsg it uses and never reads `msg_namelen` /
/// `msg_controllen` back, so unlike a receive the sets are safe to reuse; the
/// three sizes differ because `preallocate` fixes `msg_controllen`.
#[cfg(target_os = "linux")]
struct SendHeaders {
    plain: nix::sys::socket::MultiHeaders<nix::sys::socket::SockaddrStorage>,
    v4: nix::sys::socket::MultiHeaders<nix::sys::socket::SockaddrStorage>,
    v6: nix::sys::socket::MultiHeaders<nix::sys::socket::SockaddrStorage>,
}

#[cfg(target_os = "linux")]
impl SendHeaders {
    fn new() -> Self {
        use nix::sys::socket::MultiHeaders;
        Self {
            plain: MultiHeaders::preallocate(SEND_BATCH_MAX, None),
            v4: MultiHeaders::preallocate(
                SEND_BATCH_MAX,
                Some(nix::cmsg_space!(nix::libc::in_pktinfo)),
            ),
            v6: MultiHeaders::preallocate(
                SEND_BATCH_MAX,
                Some(nix::cmsg_space!(nix::libc::in6_pktinfo)),
            ),
        }
    }
}

#[cfg(target_os = "linux")]
thread_local! {
    /// Never borrowed across an `.await`.
    static SEND_HEADERS: RefCell<SendHeaders> = RefCell::new(SendHeaders::new());
}

/// At most [`SEND_BATCH_MAX`] datagrams per call; the returned count says how many
/// went out. No heap allocation once the thread's headers exist.
#[cfg(target_os = "linux")]
fn sendmmsg_batch(
    fd: RawFd,
    msgs: &[&[u8]],
    dest: Option<SocketAddr>,
    src: Option<IpAddr>,
) -> io::Result<usize> {
    use nix::sys::socket::{sendmmsg, ControlMessage, MsgFlags, SockaddrStorage};

    let n = msgs.len().min(SEND_BATCH_MAX);
    let iovs: [[IoSlice<'_>; 1]; SEND_BATCH_MAX] =
        std::array::from_fn(|i| [IoSlice::new(msgs.get(i).copied().unwrap_or_default())]);
    let addrs = [dest.map(SockaddrStorage::from); SEND_BATCH_MAX];
    let pi4 = match src {
        Some(IpAddr::V4(v4)) => Some(pktinfo_v4(v4)),
        _ => None,
    };
    let pi6 = match src {
        Some(IpAddr::V6(v6)) => Some(pktinfo_v6(v6)),
        _ => None,
    };
    let c4 = pi4.as_ref().map(|p| [ControlMessage::Ipv4PacketInfo(p)]);
    let c6 = pi6.as_ref().map(|p| [ControlMessage::Ipv6PacketInfo(p)]);
    SEND_HEADERS.with_borrow_mut(|h| {
        let (headers, cmsgs): (_, &[ControlMessage<'_>]) = match (&c4, &c6) {
            (Some(c), _) => (&mut h.v4, c),
            (_, Some(c)) => (&mut h.v6, c),
            _ => (&mut h.plain, &[]),
        };
        let results = sendmmsg(
            fd,
            headers,
            iovs[..n].iter(),
            &addrs[..n],
            cmsgs,
            MsgFlags::empty(),
        )
        .map_err(io::Error::from)?;
        Ok(results.count())
    })
}

fn pktinfo_v4(v4: Ipv4Addr) -> nix::libc::in_pktinfo {
    nix::libc::in_pktinfo {
        ipi_ifindex: 0,
        ipi_spec_dst: nix::libc::in_addr {
            s_addr: u32::from_ne_bytes(v4.octets()),
        },
        ipi_addr: nix::libc::in_addr { s_addr: 0 },
    }
}

fn pktinfo_v6(v6: Ipv6Addr) -> nix::libc::in6_pktinfo {
    nix::libc::in6_pktinfo {
        ipi6_addr: nix::libc::in6_addr {
            s6_addr: v6.octets(),
        },
        ipi6_ifindex: 0,
    }
}

/// Forward `run` (all from `client`, in order) on the session's connected
/// upstream socket with as few `sendmmsg` calls as possible. A datagram the
/// socket rejects (e.g. a pending ICMP port-unreachable) is counted and
/// skipped; the rest still go out.
async fn forward_run(
    up: &UdpSocket,
    run: &[&[u8]],
    listener: &str,
    client: SocketAddr,
    health: &Option<Arc<Backend>>,
) {
    let mut off = 0;
    while off < run.len() {
        match up
            .async_io(Interest::WRITABLE, || {
                send_batch(up.as_raw_fd(), &run[off..], None, None)
            })
            .await
        {
            Ok(k) => off += k,
            Err(e) => {
                note_port_unreachable(listener, health, &e);
                metrics::counter!(
                    m::DATAGRAMS_DROPPED,
                    "listener" => listener.to_owned(), "reason" => "upstream_send",
                )
                .increment(1);
                tracing::warn!(%listener, %client, error = %e, "udp forward to backend failed");
                off += 1;
            }
        }
    }
}

async fn send_reply(
    sock: &UdpSocket,
    data: &[u8],
    client: SocketAddr,
    src: Option<IpAddr>,
) -> io::Result<usize> {
    let Some(src) = src else {
        return sock.send_to(data, client).await;
    };
    loop {
        sock.writable().await?;
        match sock.try_io(Interest::WRITABLE, || {
            sendmsg_pktinfo(sock.as_raw_fd(), data, client, src)
        }) {
            Ok(n) => return Ok(n),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
            Err(e) => return Err(e),
        }
    }
}

fn sendmsg_pktinfo(fd: RawFd, data: &[u8], client: SocketAddr, src: IpAddr) -> io::Result<usize> {
    use nix::sys::socket::{sendmsg, ControlMessage, MsgFlags, SockaddrStorage};

    let iov = [IoSlice::new(data)];
    let dest = SockaddrStorage::from(client);

    match src {
        IpAddr::V4(v4) => {
            let pi = pktinfo_v4(v4);
            sendmsg::<SockaddrStorage>(
                fd,
                &iov,
                &[ControlMessage::Ipv4PacketInfo(&pi)],
                MsgFlags::empty(),
                Some(&dest),
            )
        }
        IpAddr::V6(v6) => {
            let pi = pktinfo_v6(v6);
            sendmsg::<SockaddrStorage>(
                fd,
                &iov,
                &[ControlMessage::Ipv6PacketInfo(&pi)],
                MsgFlags::empty(),
                Some(&dest),
            )
        }
    }
    .map_err(io::Error::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drain::{Proto, SessionMeta};

    fn addr(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    /// A minimal live session for wheel tests: no pool slot, no limits.
    async fn session(client: SocketAddr, last_ms: u64, idle_ms: u64) -> Session {
        session_tracked(&ConnTracker::new(), client, last_ms, idle_ms).await
    }

    async fn session_tracked(
        tracker: &Arc<ConnTracker>,
        client: SocketAddr,
        last_ms: u64,
        idle_ms: u64,
    ) -> Session {
        let upstream = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let limits = GlobalLimits::new(&wayhouse_config::GlobalLimits::default());
        let src = SourceLimiter::new(None);
        Session {
            id: 0,
            upstream,
            last_ms: Arc::new(AtomicU64::new(last_ms)),
            dead: Arc::new(AtomicBool::new(false)),
            backend: addr("127.0.0.1:9"),
            idle_ms,
            _guard: None,
            health: None,
            _conn_guard: tracker.track(SessionMeta {
                proto: Proto::Udp,
                listener: "t".into(),
                peer: client,
                local: addr("127.0.0.1:1"),
            }),
            _limit_guard: limits.acquire_udp().unwrap(),
            _src_guard: src.acquire(client.ip()).unwrap(),
            _reply_sock: None,
            reply_task: tokio::spawn(async {}),
        }
    }

    /// A dual-stack `[::]` socket reports an IPv4 client as `::ffff:a.b.c.d`. The
    /// parts that are policy (backend affinity, the admin `/sessions` peer) must see
    /// plain IPv4, like TCP does; the session key and replies keep the raw address.
    #[tokio::test]
    async fn a_mapped_ipv6_client_is_canonical_for_affinity_and_session_meta() {
        // Real sockets: a refused send would eject a backend through passive health.
        let mut sinks = Vec::new();
        for _ in 0..4 {
            sinks.push(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        }
        let targets: Vec<_> = sinks
            .iter()
            .map(|s| s.local_addr().unwrap().to_string())
            .collect();
        let yaml = format!(
            r#"
pools:
  - name: p
    targets: {targets:?}
    health_check:
      type: none
    balancer: consistent_hash
    hash_on: src_ip
listeners:
  - name: l
    bind: "127.0.0.1:0"
    protocol: udp
    pool: p
"#
        );
        let config = wayhouse_config::parse_str(&yaml).unwrap();
        let cfg = config.listeners[0].clone();
        let snapshot = Arc::new(ArcSwap::new(Snapshot::from_config(&config)));
        let down = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let conns = ConnTracker::new();
        let limits = GlobalLimits::new(&wayhouse_config::GlobalLimits::default());
        let src = SourceLimiter::new(None);
        let mut live = Vec::new();
        for last in 1..=24u8 {
            let plain = SocketAddr::from(([203, 0, 113, last], 4000));
            let IpAddr::V4(v4) = plain.ip() else {
                unreachable!()
            };
            let mapped = SocketAddr::new(IpAddr::V6(v4.to_ipv6_mapped()), 4000);
            let mut backends = Vec::new();
            for client in [plain, mapped] {
                let s = open_session(
                    &cfg,
                    &snapshot,
                    &conns,
                    &down,
                    src.acquire(client.ip()).unwrap(),
                    limits.acquire_udp().unwrap(),
                    client,
                    None,
                    Routed::Pool("p".into()),
                    b"x",
                )
                .await
                .unwrap_or_else(|e| panic!("{client}: {e}"));
                backends.push(s.backend);
                live.push(s);
            }
            assert_eq!(backends[0], backends[1], "affinity differs for .{last}");
        }
        let peers: Vec<_> = conns.sessions().into_iter().map(|i| i.peer).collect();
        assert_eq!(peers.len(), 48);
        assert!(peers.iter().all(SocketAddr::is_ipv4), "{peers:?}");
    }

    fn slot_of(w: &IdleWheel, key: &SessionKey) -> Option<usize> {
        w.slots.iter().position(|s| s.iter().any(|(k, _)| k == key))
    }

    #[test]
    fn sockaddr_to_std_round_trips_v4_and_v6() {
        use nix::sys::socket::SockaddrStorage;
        for a in [addr("192.0.2.7:4242"), addr("[2001:db8::7]:4242")] {
            assert_eq!(sockaddr_to_std(SockaddrStorage::from(a)), Some(a));
        }
    }

    #[test]
    fn schedule_files_at_least_one_slot_ahead() {
        let mut w = IdleWheel::new();
        let k: SessionKey = (addr("10.0.0.1:1"), None);
        // Deadline already passed: must still not land on the current hand.
        w.schedule(k, 0, 1_000, 5_000);
        assert_eq!(slot_of(&w, &k), Some(1));
    }

    #[test]
    fn schedule_rounds_down_to_whole_seconds() {
        let mut w = IdleWheel::new();
        let k: SessionKey = (addr("10.0.0.1:1"), None);
        w.schedule(k, 0, 10_000 + 3_999, 10_000);
        assert_eq!(slot_of(&w, &k), Some(3));
    }

    #[test]
    fn schedule_clamps_long_deadlines_inside_the_wheel() {
        let mut w = IdleWheel::new();
        w.hand = WHEEL_SLOTS - 2;
        let k: SessionKey = (addr("10.0.0.1:1"), None);
        // Far beyond the wheel span: clamped to WHEEL_SLOTS - 1, wrapping round.
        w.schedule(k, 0, 10_000_000, 0);
        let expect = (WHEEL_SLOTS - 2 + WHEEL_SLOTS - 1) % WHEEL_SLOTS;
        assert_eq!(slot_of(&w, &k), Some(expect));
        assert_ne!(expect, w.hand, "clamped entry must not alias the hand");
    }

    #[test]
    fn tick_skips_sessions_already_gone() {
        let mut w = IdleWheel::new();
        let k: SessionKey = (addr("10.0.0.1:1"), None);
        w.schedule(k, 0, 1_000, 0);
        let mut sessions = HashMap::new();
        assert_eq!(w.tick("t", 1_000, &mut sessions), 0);
        assert!(
            w.slots.iter().all(std::vec::Vec::is_empty),
            "stale key dropped"
        );
    }

    #[tokio::test]
    async fn tick_ignores_a_stale_entry_of_a_replaced_session() {
        let mut w = IdleWheel::new();
        let k: SessionKey = (addr("10.0.0.1:1"), None);
        // The wheel still holds the dead session's entry (id 7); the key now
        // belongs to its replacement (id 8), which is idle but has its own entry.
        w.schedule(k, 7, 1_000, 0);
        let mut replacement = session(k.0, 0, 1_000).await;
        replacement.id = 8;
        let mut sessions = HashMap::from([(k, replacement)]);
        assert_eq!(w.tick("t", 1_000, &mut sessions), 0, "stale entry skipped");
        assert_eq!(sessions.len(), 1);
        assert!(w.slots.iter().all(std::vec::Vec::is_empty));
    }

    #[tokio::test]
    async fn tick_evicts_idle_session_and_releases_its_guards() {
        let mut w = IdleWheel::new();
        let client = addr("10.0.0.1:1");
        let k: SessionKey = (client, None);
        let tracker = ConnTracker::new();
        let s = session_tracked(&tracker, client, 0, 1_000).await;
        let mut sessions = HashMap::new();
        sessions.insert(k, s);
        w.schedule(k, 0, 1_000, 0);
        assert_eq!(tracker.active(), 1);
        assert_eq!(w.tick("t", 999, &mut sessions), 0, "not idle yet: re-filed");
        assert_eq!(tracker.active(), 1);
        assert_eq!(w.tick("t", 1_000, &mut sessions), 1);
        assert!(sessions.is_empty());
        assert_eq!(tracker.active(), 0, "drain guard released on eviction");
        assert!(w.slots.iter().all(std::vec::Vec::is_empty));
    }

    #[tokio::test]
    async fn tick_refiles_a_refreshed_session_instead_of_evicting() {
        let mut w = IdleWheel::new();
        let client = addr("10.0.0.1:1");
        let k: SessionKey = (client, None);
        let s = session(client, 0, 2_000).await;
        let last = s.last_ms.clone();
        let mut sessions = HashMap::new();
        sessions.insert(k, s);
        w.schedule(k, 0, 2_000, 0);

        // A datagram at t=1.5s pushes the deadline to 3.5s.
        last.store(1_500, Ordering::Relaxed);
        assert_eq!(w.tick("t", 1_000, &mut sessions), 0); // hand -> 1
        assert_eq!(w.tick("t", 2_000, &mut sessions), 0); // hand -> 2: due, refiled
        assert!(sessions.contains_key(&k));
        assert_eq!(slot_of(&w, &k), Some(3), "re-filed at its new deadline");

        assert_eq!(w.tick("t", 3_500, &mut sessions), 1); // hand -> 3: evicted
        assert!(sessions.is_empty());
    }

    #[tokio::test]
    async fn tick_rechecks_sessions_whose_idle_outruns_the_wheel() {
        let mut w = IdleWheel::new();
        let client = addr("10.0.0.1:1");
        let k: SessionKey = (client, None);
        let span_ms = WHEEL_SLOTS as u64 * 1_000;
        let s = session(client, 0, span_ms * 2).await;
        let mut sessions = HashMap::new();
        sessions.insert(k, s);
        w.schedule(k, 0, span_ms * 2, 0);

        let mut now = 0;
        let mut evicted = 0;
        // One full revolution: the entry comes due early and must be re-filed.
        for _ in 0..WHEEL_SLOTS {
            now += 1_000;
            evicted += w.tick("t", now, &mut sessions);
        }
        assert_eq!(evicted, 0);
        assert!(sessions.contains_key(&k));
        assert_eq!(
            w.slots.iter().map(Vec::len).sum::<usize>(),
            1,
            "exactly one entry"
        );

        // Keep ticking until the real deadline: evicted exactly then.
        while sessions.contains_key(&k) {
            now += 1_000;
            evicted += w.tick("t", now, &mut sessions);
            assert!(now <= span_ms * 2 + 1_000, "evicted late at {now}");
        }
        assert_eq!(evicted, 1);
        assert!(now >= span_ms * 2, "evicted early at {now}");
    }
    fn nonblocking_pair() -> (std::net::UdpSocket, std::net::UdpSocket) {
        let a = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let b = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        for s in [&a, &b] {
            s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        }
        (a, b)
    }

    fn recv_all(sock: &std::net::UdpSocket, n: usize) -> Vec<(Vec<u8>, SocketAddr)> {
        let mut buf = [0u8; 256];
        (0..n)
            .map(|_| {
                let (len, from) = sock.recv_from(&mut buf).unwrap();
                (buf[..len].to_vec(), from)
            })
            .collect()
    }

    #[test]
    fn send_batch_delivers_every_datagram_in_order_to_a_destination() {
        let (tx, rx) = nonblocking_pair();
        let msgs: [&[u8]; 4] = [b"one", b"", b"three", b"four"];
        let sent = send_batch(tx.as_raw_fd(), &msgs, Some(rx.local_addr().unwrap()), None).unwrap();
        assert_eq!(
            sent, 4,
            "one sendmmsg takes the whole batch on an idle socket"
        );
        let got = recv_all(&rx, 4);
        let payloads: Vec<&[u8]> = got.iter().map(|(p, _)| p.as_slice()).collect();
        assert_eq!(payloads, msgs);
        assert!(got
            .iter()
            .all(|(_, from)| *from == tx.local_addr().unwrap()));
    }

    #[test]
    fn send_batch_on_a_connected_socket_needs_no_destination() {
        let (tx, rx) = nonblocking_pair();
        tx.connect(rx.local_addr().unwrap()).unwrap();
        let msgs: [&[u8]; 3] = [b"a", b"bb", b"ccc"];
        assert_eq!(send_batch(tx.as_raw_fd(), &msgs, None, None).unwrap(), 3);
        let got = recv_all(&rx, 3);
        let payloads: Vec<&[u8]> = got.iter().map(|(p, _)| p.as_slice()).collect();
        assert_eq!(payloads, msgs);
    }

    #[test]
    fn send_batch_sets_the_source_address_from_pktinfo() {
        // Wildcard-bound sender, like the prefix-mode listen socket.
        let tx = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
        let rx = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let msgs: [&[u8]; 3] = [b"x", b"y", b"z"];
        let src = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));
        let sent = send_batch(
            tx.as_raw_fd(),
            &msgs,
            Some(rx.local_addr().unwrap()),
            Some(src),
        )
        .unwrap();
        assert_eq!(sent, 3);
        for (_, from) in recv_all(&rx, 3) {
            assert_eq!(from.ip(), src, "every datagram carries the pktinfo source");
        }
    }

    #[test]
    fn reply_batch_recv_pulls_every_queued_datagram_in_one_call() {
        let (tx, rx) = nonblocking_pair();
        tx.connect(rx.local_addr().unwrap()).unwrap();
        rx.connect(tx.local_addr().unwrap()).unwrap();
        rx.set_nonblocking(true).unwrap();
        for i in 0..5u8 {
            tx.send(&vec![i; usize::from(i) + 1]).unwrap();
        }
        // Loopback delivery is synchronous, so all five are queued already.
        let mut batch = ReplyBatch::new();
        let n = batch.recv(rx.as_raw_fd()).unwrap();
        assert_eq!(n, 5);
        for i in 0..n {
            assert_eq!(batch.at(i), vec![i as u8; i + 1].as_slice());
        }
        let err = batch.recv(rx.as_raw_fd()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
    }

    // --- relay_run: the send loop behind relay_batch, with a fake send layer ---

    /// Fake `sendmmsg`: each call takes the next scripted outcome and records how
    /// many datagrams it was offered.
    type Offered = std::rc::Rc<RefCell<Vec<usize>>>;

    fn scripted(
        script: Vec<io::Result<usize>>,
    ) -> (impl FnMut(&[&[u8]]) -> io::Result<usize>, Offered) {
        let offered = std::rc::Rc::new(RefCell::new(Vec::new()));
        let log = offered.clone();
        let mut script = script.into_iter();
        let send = move |msgs: &[&[u8]]| {
            log.borrow_mut().push(msgs.len());
            script.next().expect("send called more often than scripted")
        };
        (send, offered)
    }

    const MSGS: [&[u8]; 5] = [b"m0", b"m1", b"m2", b"m3", b"m4"];

    #[test]
    fn relay_run_sends_the_whole_batch_in_one_call_when_the_socket_takes_it() {
        let (send, offered) = scripted(vec![Ok(5)]);
        let r = relay_run(&MSGS, send);
        assert_eq!(r.sent, 5);
        assert!(matches!(r.rest, Rest::Done));
        assert_eq!(*offered.borrow(), [5]);
    }

    #[test]
    fn relay_run_resends_the_remainder_after_a_partial_count() {
        let (send, offered) = scripted(vec![Ok(2), Ok(1), Ok(2)]);
        let r = relay_run(&MSGS, send);
        assert_eq!(r.sent, 5);
        assert!(matches!(r.rest, Rest::Done));
        assert_eq!(
            *offered.borrow(),
            [5, 3, 2],
            "each call offers only the unsent tail"
        );
    }

    #[test]
    fn relay_run_hands_back_exactly_the_unsent_tail_on_would_block() {
        let (send, _) = scripted(vec![Ok(2), Err(io::Error::from(io::ErrorKind::WouldBlock))]);
        let r = relay_run(&MSGS, send);
        assert_eq!(r.sent, 2);
        match r.rest {
            Rest::Blocked(tail) => {
                assert_eq!(tail, [b"m2".to_vec(), b"m3".to_vec(), b"m4".to_vec()])
            }
            _ => panic!("expected Blocked"),
        }
    }

    #[test]
    fn relay_run_blocked_on_the_first_call_keeps_the_whole_batch() {
        let (send, _) = scripted(vec![Err(io::Error::from(io::ErrorKind::WouldBlock))]);
        let r = relay_run(&MSGS, send);
        assert_eq!(r.sent, 0);
        assert!(matches!(r.rest, Rest::Blocked(t) if t.len() == 5));
    }

    #[test]
    fn relay_run_reports_a_hard_error_with_the_count_already_sent() {
        let (send, _) = scripted(vec![
            Ok(3),
            Err(io::Error::from(io::ErrorKind::PermissionDenied)),
        ]);
        let r = relay_run(&MSGS, send);
        assert_eq!(r.sent, 3);
        assert!(matches!(r.rest, Rest::Failed(e) if e.kind() == io::ErrorKind::PermissionDenied));
    }

    // --- real sockets: AF_UNIX datagram pairs block when the peer's queue is full,
    // unlike loopback UDP, so they reach WouldBlock and partial counts for real ---

    fn unix_dgram_pair() -> (std::net::UdpSocket, std::net::UdpSocket) {
        use nix::sys::socket::{socketpair, AddressFamily, SockFlag, SockType};
        let (a, b) = socketpair(
            AddressFamily::Unix,
            SockType::Datagram,
            None,
            SockFlag::SOCK_NONBLOCK,
        )
        .unwrap();
        (a.into(), b.into())
    }

    const FILLER: &[u8] = b"fillfill";

    /// Send equal-sized datagrams until the socket reports `WouldBlock`.
    fn fill_until_blocked(tx: &std::net::UdpSocket) -> usize {
        let mut n = 0;
        loop {
            match send_one(tx.as_raw_fd(), FILLER, None, None) {
                Ok(_) => n += 1,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return n,
                Err(e) => panic!("unexpected send error: {e}"),
            }
        }
    }

    fn drain(rx: &std::net::UdpSocket) -> Vec<Vec<u8>> {
        use nix::sys::socket::{recv, MsgFlags};
        let mut out = Vec::new();
        let mut buf = [0u8; 64];
        while let Ok(n) = recv(rx.as_raw_fd(), &mut buf, MsgFlags::MSG_DONTWAIT) {
            out.push(buf[..n].to_vec());
        }
        out
    }

    #[test]
    fn send_batch_reports_would_block_when_the_socket_takes_nothing() {
        let (tx, rx) = unix_dgram_pair();
        let queued = fill_until_blocked(&tx);
        assert!(queued > 0);
        let msgs: [&[u8]; 3] = [b"aaaaaaaa", b"bbbbbbbb", b"cccccccc"];
        let err = send_batch(tx.as_raw_fd(), &msgs, None, None).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(drain(&rx).len(), queued, "a blocked batch sent nothing");
    }

    #[test]
    fn send_batch_returns_a_partial_count_when_the_socket_fills_mid_batch() {
        let (tx, rx) = unix_dgram_pair();
        let queued = fill_until_blocked(&tx);
        // Free exactly one slot.
        let mut one = [0u8; 64];
        nix::sys::socket::recv(
            rx.as_raw_fd(),
            &mut one,
            nix::sys::socket::MsgFlags::MSG_DONTWAIT,
        )
        .unwrap();
        let msgs: [&[u8]; 4] = [b"aaaaaaaa", b"bbbbbbbb", b"cccccccc", b"dddddddd"];
        let sent = send_batch(tx.as_raw_fd(), &msgs, None, None).unwrap();
        assert_eq!(sent, 1, "one free slot takes one datagram of the four");
        let got = drain(&rx);
        assert_eq!(got.len(), queued, "queue refilled to its limit");
        assert_eq!(got.last().unwrap(), b"aaaaaaaa");
    }

    #[tokio::test]
    async fn forward_run_waits_out_a_full_socket_and_loses_nothing() {
        let (a, b) = unix_dgram_pair();
        let queued = fill_until_blocked(&a);
        let up = Arc::new(UdpSocket::from_std(a).unwrap());
        let msgs: Vec<Vec<u8>> = (b'0'..b'4').map(|c| vec![c; FILLER.len()]).collect();
        let mut task = tokio::spawn({
            let (up, msgs) = (up.clone(), msgs.clone());
            async move {
                let run: Vec<&[u8]> = msgs.iter().map(Vec::as_slice).collect();
                forward_run(&up, &run, "t", addr("127.0.0.1:9"), &None).await;
            }
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut task)
                .await
                .is_err(),
            "forward_run must wait while the socket is full"
        );
        let mut got = drain(&b);
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("forward_run finishes once the peer drains")
            .unwrap();
        got.extend(drain(&b));
        let mut want = vec![FILLER.to_vec(); queued];
        want.extend(msgs);
        assert_eq!(got, want, "every datagram arrives, in order, exactly once");
    }

    #[tokio::test]
    async fn relay_batch_sends_a_received_batch_to_the_client_in_order() {
        let (tx, rx) = nonblocking_pair();
        tx.connect(rx.local_addr().unwrap()).unwrap();
        rx.connect(tx.local_addr().unwrap()).unwrap();
        rx.set_nonblocking(true).unwrap();
        for i in 0..6u8 {
            tx.send(&vec![i; usize::from(i) + 1]).unwrap();
        }
        let mut batch = ReplyBatch::new();
        let n = batch.recv(rx.as_raw_fd()).unwrap();
        let client = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let out = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        out.writable().await.unwrap();
        let r = relay_batch(&out, &batch, n, client.local_addr().unwrap(), None);
        assert_eq!(r.sent, 6);
        assert!(matches!(r.rest, Rest::Done));
        let got = recv_all(&client, 6);
        for (i, (payload, from)) in got.iter().enumerate() {
            assert_eq!(payload, &vec![i as u8; i + 1]);
            assert_eq!(*from, out.local_addr().unwrap());
        }
    }

    // --- allocation harness (#167): counts heap allocations on the batch paths ---

    /// Counts allocations per thread, so concurrent tests do not see each other.
    struct CountingAlloc;

    thread_local! {
        static ALLOCS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    }

    fn bump() {
        let _ = ALLOCS.try_with(|c| c.set(c.get() + 1));
    }

    // SAFETY: forwards every call unchanged to the system allocator.
    unsafe impl std::alloc::GlobalAlloc for CountingAlloc {
        unsafe fn alloc(&self, l: std::alloc::Layout) -> *mut u8 {
            bump();
            std::alloc::System.alloc(l)
        }
        unsafe fn alloc_zeroed(&self, l: std::alloc::Layout) -> *mut u8 {
            bump();
            std::alloc::System.alloc_zeroed(l)
        }
        unsafe fn realloc(&self, p: *mut u8, l: std::alloc::Layout, n: usize) -> *mut u8 {
            bump();
            std::alloc::System.realloc(p, l, n)
        }
        unsafe fn dealloc(&self, p: *mut u8, l: std::alloc::Layout) {
            std::alloc::System.dealloc(p, l);
        }
    }

    #[global_allocator]
    static COUNTING: CountingAlloc = CountingAlloc;

    /// Heap allocations `f` made on this thread.
    fn allocs_in<R>(f: impl FnOnce() -> R) -> (R, u64) {
        let before = ALLOCS.with(std::cell::Cell::get);
        let r = f();
        (r, ALLOCS.with(std::cell::Cell::get) - before)
    }

    #[test]
    fn the_allocation_counter_sees_allocations() {
        let (_, none) = allocs_in(|| 1 + 1);
        assert_eq!(none, 0);
        let (_, one) = allocs_in(|| std::hint::black_box(Vec::<u8>::with_capacity(8)));
        assert_eq!(one, 1);
    }

    /// The allocation ceilings below are the measured cost of the current code, one
    /// full batch (`REPLY_BATCH_SIZE` / `RECV_BATCH` datagrams) per call. They are a
    /// regression guard, not a target: a change that lowers a count should lower its
    /// ceiling in the same commit. A dependency bump (`nix`, `tokio`, the allocator) can
    /// move a count by one: re-baseline it after checking why, don't loosen blindly.
    /// Run with `--nocapture` to see the numbers.
    fn check_allocs(what: &str, got: u64, ceiling: u64) {
        eprintln!("{what}: {got} allocations per call");
        assert!(
            got <= ceiling,
            "{what}: {got} allocations, ceiling {ceiling} (see the comment above check_allocs)"
        );
    }

    #[test]
    fn send_batch_allocations_per_call() {
        let (tx, rx) = nonblocking_pair();
        let payload = [7u8; 32];
        let msgs: Vec<&[u8]> = vec![&payload; REPLY_BATCH_SIZE];

        tx.connect(rx.local_addr().unwrap()).unwrap();
        send_batch(tx.as_raw_fd(), &msgs, None, None).unwrap(); // warm the scratch
        let (sent, n) = allocs_in(|| send_batch(tx.as_raw_fd(), &msgs, None, None).unwrap());
        assert_eq!(sent, REPLY_BATCH_SIZE);
        check_allocs("send_batch, connected socket", n, 0);
    }

    #[test]
    fn send_batch_with_pktinfo_allocations_per_call() {
        let tx = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
        let rx = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let payload = [7u8; 32];
        let msgs: Vec<&[u8]> = vec![&payload; REPLY_BATCH_SIZE];
        let src = Some(IpAddr::V4(Ipv4Addr::LOCALHOST));
        let dest = Some(rx.local_addr().unwrap());
        send_batch(tx.as_raw_fd(), &msgs, dest, src).unwrap(); // warm the scratch
        let (sent, n) = allocs_in(|| send_batch(tx.as_raw_fd(), &msgs, dest, src).unwrap());
        assert_eq!(sent, REPLY_BATCH_SIZE);
        check_allocs("send_batch, destination + pktinfo", n, 0);
    }

    #[test]
    fn reply_batch_recv_allocations_per_call() {
        let (tx, rx) = nonblocking_pair();
        tx.connect(rx.local_addr().unwrap()).unwrap();
        rx.connect(tx.local_addr().unwrap()).unwrap();
        rx.set_nonblocking(true).unwrap();
        for _ in 0..REPLY_BATCH_SIZE {
            tx.send(&[1u8; 32]).unwrap();
        }
        let mut batch = ReplyBatch::new();
        let (got, n) = allocs_in(|| batch.recv(rx.as_raw_fd()).unwrap());
        assert_eq!(got, REPLY_BATCH_SIZE);
        check_allocs("ReplyBatch::recv", n, 1);
    }

    #[test]
    fn relay_batch_allocations_per_call() {
        let (tx, rx) = nonblocking_pair();
        let mut batch = ReplyBatch::new();
        batch.lens.extend([32; REPLY_BATCH_SIZE]);
        let out = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _g = rt.enter();
        out.set_nonblocking(true).unwrap();
        let out = UdpSocket::from_std(out).unwrap();
        rt.block_on(out.writable()).unwrap();
        let client = rx.local_addr().unwrap();
        relay_batch(&out, &batch, REPLY_BATCH_SIZE, client, None); // warm the scratch
        let (r, n) = allocs_in(|| {
            relay_batch(
                &out,
                &batch,
                REPLY_BATCH_SIZE,
                rx.local_addr().unwrap(),
                None,
            )
        });
        assert_eq!(r.sent, REPLY_BATCH_SIZE);
        check_allocs("relay_batch", n, 0);
        drop(tx);
    }

    #[test]
    fn recv_batch_ingress_allocations_per_call() {
        let (tx, rx) = nonblocking_pair();
        rx.set_nonblocking(true).unwrap();
        for _ in 0..RECV_BATCH {
            tx.send_to(&[1u8; 32], rx.local_addr().unwrap()).unwrap();
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _g = rt.enter();
        let sock = UdpSocket::from_std(rx).unwrap();
        let mut batch = RecvBatch::new();
        let (got, n) = allocs_in(|| batch.recv_now(&sock, UdpMode::Plain, 0).unwrap());
        assert_eq!(got, RECV_BATCH);
        check_allocs("RecvBatch::recv_now, plain", n, 2);
    }

    /// Micro-benchmark of the reply path's batch calls (#167), to decide whether
    /// removing the per-call allocations is worth it:
    /// `make bench-udp-batch` (release build, prints ns and allocations per
    /// 16-datagram send + receive round).
    #[test]
    #[ignore = "benchmark; run via `make bench-udp-batch`"]
    fn bench_batch_round_trip() {
        const ROUNDS: u32 = 200_000;
        let (tx, rx) = nonblocking_pair();
        tx.connect(rx.local_addr().unwrap()).unwrap();
        rx.connect(tx.local_addr().unwrap()).unwrap();
        rx.set_nonblocking(true).unwrap();
        let payload = [7u8; 64];
        let msgs: Vec<&[u8]> = vec![&payload; REPLY_BATCH_SIZE];
        let mut batch = ReplyBatch::new();
        let mut round = || {
            let sent = send_batch(tx.as_raw_fd(), &msgs, None, None).unwrap();
            let mut got = 0;
            while got < sent {
                match batch.recv(rx.as_raw_fd()) {
                    Ok(n) => got += n,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::hint::spin_loop(),
                    Err(e) => panic!("recv failed: {e}"),
                }
            }
        };
        for _ in 0..1_000 {
            round();
        }
        let start = std::time::Instant::now();
        let (_, allocs) = allocs_in(|| (0..ROUNDS).for_each(|_| round()));
        let per = start.elapsed().as_nanos() / u128::from(ROUNDS);
        eprintln!(
            "bench_batch_round_trip: {per} ns and {:.2} allocations per round of {REPLY_BATCH_SIZE} datagrams",
            allocs as f64 / f64::from(ROUNDS),
        );
    }

    // --- scratch reuse must not leak state from one call into the next ---

    #[test]
    fn reply_batch_recv_called_repeatedly_reports_each_datagram_exactly() {
        let (tx, rx) = nonblocking_pair();
        tx.connect(rx.local_addr().unwrap()).unwrap();
        rx.connect(tx.local_addr().unwrap()).unwrap();
        rx.set_nonblocking(true).unwrap();
        let mut batch = ReplyBatch::new();
        for round in 0..4usize {
            let count = [REPLY_BATCH_SIZE, 3, 1, 9][round];
            for i in 0..count {
                tx.send(&vec![(round * 16 + i) as u8; (i * 7 + round) % 40 + 1])
                    .unwrap();
            }
            assert_eq!(batch.recv(rx.as_raw_fd()).unwrap(), count, "round {round}");
            for i in 0..count {
                assert_eq!(
                    batch.at(i),
                    vec![(round * 16 + i) as u8; (i * 7 + round) % 40 + 1].as_slice(),
                    "round {round} datagram {i}"
                );
            }
        }
    }

    #[test]
    fn send_batch_alternating_addressing_modes_never_leaks_between_calls() {
        // One wildcard socket, called with no pktinfo, v4 pktinfo and back: the
        // reused header sets must each carry exactly their own control data.
        let tx = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
        let rx = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let dest = Some(rx.local_addr().unwrap());
        let src2 = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));
        let src3 = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 3));
        let msgs: [&[u8]; 3] = [b"p", b"q", b"r"];
        for src in [None, Some(src2), None, Some(src3), Some(src2), None] {
            assert_eq!(send_batch(tx.as_raw_fd(), &msgs, dest, src).unwrap(), 3);
            for (i, (payload, from)) in recv_all(&rx, 3).into_iter().enumerate() {
                assert_eq!(payload, msgs[i]);
                if let Some(src) = src {
                    assert_eq!(from.ip(), src);
                }
            }
        }
    }

    #[test]
    fn send_batch_with_a_v6_source_sets_the_pktinfo_and_does_not_leak_into_v4_calls() {
        let Ok(rx) = std::net::UdpSocket::bind("[::1]:0") else {
            return; // no IPv6 loopback in this environment
        };
        let tx = std::net::UdpSocket::bind("[::]:0").unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let dest = Some(rx.local_addr().unwrap());
        let src = IpAddr::V6(std::net::Ipv6Addr::LOCALHOST);
        let msgs: [&[u8]; 2] = [b"p", b"q"];
        // v6 pktinfo, then no cmsg, then v6 again: each call carries only its own header set.
        for src in [Some(src), None, Some(src)] {
            assert_eq!(send_batch(tx.as_raw_fd(), &msgs, dest, src).unwrap(), 2);
            for (i, (payload, from)) in recv_all(&rx, 2).into_iter().enumerate() {
                assert_eq!(payload, msgs[i]);
                assert_eq!(from.ip(), src.unwrap_or(from.ip()));
            }
        }
    }

    #[test]
    fn send_batch_without_a_destination_after_one_with_a_destination_uses_the_connected_peer() {
        let (tx, rx) = nonblocking_pair();
        tx.connect(rx.local_addr().unwrap()).unwrap();
        let other = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        other
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let msgs: [&[u8]; 2] = [b"a", b"b"];
        // The thread's header set last carried an explicit destination; the next call has none
        // and must go to the connected peer, not to the stale address.
        let to_other = Some(other.local_addr().unwrap());
        assert_eq!(
            send_batch(tx.as_raw_fd(), &msgs, to_other, None).unwrap(),
            2
        );
        assert_eq!(recv_all(&other, 2).len(), 2);
        assert_eq!(send_batch(tx.as_raw_fd(), &msgs, None, None).unwrap(), 2);
        let got = recv_all(&rx, 2);
        assert_eq!(got[0].0, b"a");
        assert_eq!(got[1].0, b"b");
        let mut buf = [0u8; 8];
        assert!(
            other.recv(&mut buf).is_err(),
            "nothing more for the stale destination"
        );
    }

    #[test]
    fn send_batch_longer_than_the_scratch_sends_a_prefix_and_reports_the_count() {
        let (tx, rx) = nonblocking_pair();
        tx.connect(rx.local_addr().unwrap()).unwrap();
        let payloads: Vec<[u8; 2]> = (0..40u8).map(|i| [i, i]).collect();
        let msgs: Vec<&[u8]> = payloads.iter().map(<[u8; 2]>::as_slice).collect();
        let mut off = 0;
        while off < msgs.len() {
            let k = send_batch(tx.as_raw_fd(), &msgs[off..], None, None).unwrap();
            assert!((1..=REPLY_BATCH_SIZE).contains(&k), "took {k}");
            off += k;
        }
        let got = recv_all(&rx, 40);
        for (i, (payload, _)) in got.iter().enumerate() {
            assert_eq!(payload, &payloads[i], "datagram {i}");
        }
    }
}
