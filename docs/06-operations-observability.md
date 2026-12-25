# 06 – Operations & observability

## Metrics (Prometheus)

### Listener / connections
- `wayhouse_listener_connections_total{listener,result}` – `result` =
  `accepted|no_route|sniffer_reject` (`sniffer_reject`: a `sniffer` sniffer
  returned a `reject` hint for the first bytes; the connection is dropped
  before routing). ACL / rate-limit / geo / cap rejections do **not** get a
  `result` value here — they increment `wayhouse_filter_blocked_total` instead
  (see "Security / filter chain" below), and a resolver miss/error is folded
  into `no_route` rather than its own value. No `protocol` label — split by
  `listener` name instead (a listener has one fixed protocol).
- `wayhouse_active_connections{listener}` (gauge) — no `protocol` label.
- `wayhouse_active_udp_sessions{listener}` (gauge)
- `wayhouse_connection_duration_seconds{listener}` (histogram) — no `pool` label
  (a connection's pool can change across a reload; the listener is stable).

### Throughput
- `wayhouse_bytes_total{listener,dir}` – `dir` = `c2s|s2c`. No `pool` label.
- `wayhouse_packets_total{listener,dir}` (UDP). No `pool` label.
- `wayhouse_datagrams_dropped_total{listener,reason}` — v0 `reason` =
  `no_route|no_backend|upstream_bind|upstream_send|outside_prefix|draining|reply_bind|first_packet_gate|sniffer_reject|pending_full`
  (`outside_prefix`: prefix-mode listener, datagram destination not in `prefix`;
  `first_packet_gate`: `first_packet_gate` listener, first datagram not recognised;
  `sniffer_reject`: a `sniffer` sniffer returned a `reject` hint — no session, no reply;
  `pending_full`: a new session's external resolver call is still in flight and the
  per-worker pending cap (1024 sessions, 1 MiB buffered) or the per-session buffer (4 datagrams) is full)

### Upstream / pool
- `wayhouse_pool_backends{pool,state}` (gauge; `state` = healthy|unhealthy|draining|disabled)
- `wayhouse_backend_active_sessions{pool,backend}` (gauge)
- `wayhouse_backend_connect_errors_total{pool,backend,kind}` – `kind` = `timeout|refused|unreachable`
- `wayhouse_healthcheck_total{pool,backend,result}`
- `wayhouse_lb_selections_total{pool,strategy,result}` – `strategy` =
  `round_robin|least_conn|consistent_hash|weighted`; `result` = `ok|no_backend|at_capacity`
- `wayhouse_route_hints_applied_total{listener}` – a `POST /route-hint` entry decided
  routing for a connection / UDP session
- `wayhouse_proxy_protocol_headers_total{pool,version}` – `version` = `v1|v2|v2-udp`; a
  PROXY protocol header was prepended to an upstream connection (TCP) or the first
  datagram of a session (UDP `v2-udp`). `pool="(resolver target)"` for a pool-less
  resolver `target` connection (the header form comes from the resolver's
  `proxy_protocol:`)

### Backend discovery
- `wayhouse_discovery_refresh_total{pool,kind,result}` – `kind` =
  `dns_srv|consul|kubernetes|tunnel`; `result` = `ok|empty|error|withdrawn`. One
  per refresh attempt. `empty` / `error` keep the last-known-good backend set (the
  pool is never cleared by a failed refresh). `withdrawn` (`tunnel` only) means the
  controller deleted or expired an origin this proxy had seen: the pool's set is
  cleared.
- `wayhouse_discovery_backends{pool}` (gauge) – addresses returned by the pool's
  source at its last successful refresh.

### Security / filter chain
- `wayhouse_accept_errors_total{listener}` (counter, #174) – a TCP `accept` failed,
  typically `EMFILE` (out of file descriptors). The
  worker pauses 50 ms, doubling to 1 s, until an accept succeeds, and logs at most
  one `accept failed` warning per second with a `suppressed` count; this counter
  carries the full rate. A failure that only concerns the one dropped connection
  (`ECONNABORTED`, `ECONNRESET`, `ECONNREFUSED`) is counted but neither pauses the worker
  nor logs (#239).
- `wayhouse_filter_blocked_total{listener,filter}` – `filter` = `acl` | `geo` |
  `rate_ip` | `rate_net` | `src_conn_ip` | `src_conn_net` | `max_conn` |
  `max_udp` | `max_new_rate`; a connection / new UDP session was dropped by the
  pre-routing filter chain — `acl` = source-IP allow/deny, `geo` = GeoIP country
  allow/deny (or the DB failed to load and the listener fails closed), `rate_ip`
  / `rate_net` = the per-listener per-IP / per-/24 (per-/64) token bucket was
  empty, `src_conn_ip` / `src_conn_net` = the per-listener concurrent per-source
  connection / session cap was reached, `max_conn` / `max_udp` / `max_new_rate` =
  a process-wide `settings.limits` cap was hit

### Sniffers
- `wayhouse_sniffer_calls_total{name,result}` – `result` = `ok` | `unrecognised` |
  `timeout` | `trap` | `bad_output`; one increment per `sniff()` call through
  the WASM loader. `timeout` = the epoch-interruption deadline
  (`settings.sniffers.call_timeout_ms`) fired; `trap` = any other WASM trap or
  an instantiation failure; `bad_output` = the sniffer returned a result the
  host couldn't decode as a `RouteHint`.
- `wayhouse_sniffer_call_seconds{name}` (histogram) – wall-clock time of one
  `sniff()` call, instantiation included.

### Resolver
- `wayhouse_resolver_requests_total{resolver,result}` – `ok|empty|timeout|error`
- `wayhouse_resolver_cache_total{resolver,result}` – `hit|hit_negative|miss|stale|uncacheable`

### Proxy internals
- `wayhouse_config_reload_total{result}` / `wayhouse_config_version` (gauge, timestamp)
- `wayhouse_feature_enabled{flag}` (1 on, 0 off or not in this build) and
  `wayhouse_feature_source{flag,source}` (1 for the source the value comes from); on the proxy and
  the controller
- `wayhouse_listener_bind_failures_total{listener}` – a reload could not (re)bind the
  listener (port taken by another process, no permission, bad address). The previous
  listener, if any, keeps running; every later reload retries (even of an unchanged
  file). Startup refuses to run
  instead.
- `wayhouse_build_info{component,version,commit}` (gauge, always `1`) — set once at
  startup; the same label set on `wayhouse` (`component="wayhouse"`) and every fleet
  binary. `commit` is a 12-char git SHA baked in at build time
  (`crates/wayhouse-http/build.rs`): the `WAYHOUSE_GIT_SHA` environment variable if set
  (the Docker build arg, since the build has no `.git`), else `git rev-parse`,
  else `"unknown"` (e.g. a source tarball).
- `wayhouse_fd_open` (gauge, no labels) — this process's open file descriptor count
  (`/proc/self/fd` on Linux; absent elsewhere), sampled every 5 s by a small
  background task (`crates/wayhouse/src/procinfo.rs`), independent of the
  health-check sweep.
- `wayhouse_fd_limit` (gauge, no labels) — this process's `RLIMIT_NOFILE` soft
  limit (`getrlimit`, via `nix`), sampled once at startup (it doesn't change
  at runtime).
- `wayhouse_tls_handshakes_refused_total{reason="per_source"|"rate"}` (counter) — TLS
  connections to the admin API closed at the door: the source already had its cap
  of handshakes in flight, or was opening connections faster than its rate.
  Counted in `wayhouse-http` (its name lives in `wayhouse_http::tls`, not `metrics_defs.rs`,
  which `wayhouse-http` cannot depend on). Exposed on `wayhouse`'s `/metrics` and on the
  fleet binaries' (below). Present only when that listener serves TLS.
- `wayhouse_tls_handshakes_evicted_total` (counter, no labels) — pending handshakes
  dropped to make room at the global cap (same notes).
- `wayhouse_gossip_members` (gauge, no labels) — current SWIM member count in this
  instance's Tier-2 gossip mesh (`docs/10` "Tier 2", `wayhouse-core::
  gossip`). Present only when `settings.gossip` is set.
- `wayhouse_gossip_messages_total{direction="sent"|"received"}` (counter, phase
  13) — gossip datagrams that passed HMAC verification.
- `wayhouse_gossip_auth_rejected_total` (counter, no labels) — gossip
  datagrams dropped for a missing/invalid HMAC tag; never trusted, never
  forwarded to the SWIM state machine.
- `wayhouse_gossip_stale_rejected_total` (counter, no labels) — authentic gossip
  datagrams dropped because their sender timestamp is more than 30 s from this
  node's clock (a replay, or an instance with a skewed clock; keep NTP running).
- `wayhouse_gossip_version_rejected_total` (counter, no labels, #185) — authentic,
  fresh gossip datagrams dropped because their magic or version byte is not this build's
  gossip version: a peer on an incompatible release. Dropped before decoding; the
  first one per process is logged as a warning.
- `wayhouse_gossip_registers_dropped_total{reason="future"|"non_member"}` (counter) —
  authentic gossip health registers dropped because their timestamp is more than 60 s
  ahead of this node's clock (the origin's clock runs fast; keep NTP running) or their
  origin is not a current member. Each origin also gets a `warn` log line at most once
  a minute.
- `wayhouse_secret_refresh_failures_total{name}` (counter) — a token file could not be read,
  or held a value that would be refused at start, so the last good value stays in use. Emitted by
  the controller, aggregator, proxy, UI and web-sync (the agent and certsync serve no metrics and
  only log it); the name lives in `wayhouse_http::live_secret`.
- `wayhouse_protocol_mismatch_total{route_group="controller"|"aggregator"|"raft"|"proxy"}`
  (counter, #185) — component requests refused with `426` because the caller's
  `X-Wayhouse-Protocol` major differs, is not `<major>.<minor>`, or (on component
  routes) is missing. Emitted by the controller, aggregator and proxy; see
  [10](10-distributed-control-plane.md) "Versioning".
- `wayhouse_backend_domain_down{pool,backend}` (gauge, 0/1) — whether
  the Tier-2 domain quorum is currently overriding this backend to down.
  Independent of, and unable to clear, the backend's own local `healthy`
  flag (`wayhouse_pool_backends`'s `healthy`/`unhealthy` counts already reflect
  the combined result).

**Added RTT**: no built-in RTT SLO metric exists yet — `make bench`'s added
p50/p99 (vs. NFR N1/N2) is the closest thing today, measured out-of-band, not
exported as a `/metrics` series. See "Planned / not yet built" below.

### `wayhouse-web-sync` (web proxy, [web-proxy.md](web-proxy.md))

Served on the sync's own `GET /metrics` (`--metrics-listen`, default `127.0.0.1:9904`).

- `wayhouse_web_sync_last_ok` (gauge) — unix time of the last cycle that left Caddy on the intended
  configuration (loaded, or already identical). Alert on `time() - this`.
- `wayhouse_web_sync_loads_total` (counter) — documents Caddy accepted.
- `wayhouse_web_sync_rejects_total` (counter) — documents Caddy refused (4xx); it keeps its previous
  configuration, and the sync does not resend the same document.
- `wayhouse_web_sync_errors_total{stage="read"|"render"|"send"}` (counter) — cycles that failed before
  Caddy had a new document: `read` Wayhouse (`/web`, `/pools`), `render` (including unreadable
  certificate files), `send` (Caddy unreachable, timeout, 5xx).
- `wayhouse_web_sync_last_render_seconds` (gauge) — how long the last render took.

**Controller ACME (`--acme`)**, on the current leader's `/metrics` (a follower emits none of these), not on `wayhouse`'s (these are
registered by `wayhouse-controller`, not in `metrics_defs.rs`): `wayhouse_acme_cert_expiry_seconds{site}`,
`wayhouse_acme_issue_total{result}` and `wayhouse_acme_held`; see [`acme.md`](acme.md).

### Planned / not yet built

Documented here as real future work, not implemented — none of these exist in
`metrics_defs.rs` today, so don't expect them on `/metrics` yet:

- **`wayhouse_resolver_latency_seconds{resolver}`**, **`wayhouse_session_setup_seconds{listener,phase}`**,
  **`wayhouse_worker_busy_ratio{worker}`** — plausible finer-grained latency /
  saturation instrumentation, deferred until a real debugging need shows the
  existing aggregate metrics (`wayhouse_resolver_requests_total`,
  `wayhouse-bench`'s added-latency numbers) aren't enough to explain a slowdown.
  Not worth the hot-path cost speculatively.
- ~~`wayhouse_resolver_cache{resolver,state}`~~ / ~~`wayhouse_buffer_pool_exhausted_total`~~
  — dropped from the plan: the former was a duplicate of
  `wayhouse_resolver_cache_total` above (typo'd as a second metric), the latter
  described a buffer-pool architecture that was never built (per-worker fixed
  buffers replaced it early on — see `docs/09` "Key libraries").

## Connection logs

Log lines use `tracing` and go to standard error. `WAYHOUSE_LOG` sets the filter (default `info`).

- A closed **TCP** connection is one `info` event, `connection closed`, with `listener`, `peer`,
  `backend`, `bytes_c2s`, `bytes_s2c` and `duration_ms`.
- A TCP connection that fails before the byte pump starts is one `warn` event, `connection failed`,
  with the typed error.
- UDP sessions have **no per session log line**. Their numbers are in the metrics
  (`wayhouse_active_udp_sessions`, `wayhouse_bytes_total` and the dropped-datagram counters).

**Not built yet:** a structured JSON event on every session close with the route, resolver, pool,
packet counts, setup time and a `close_reason` (`client_close`, `backend_close`, `idle_timeout`,
`drain`, `limit`, `backend_down` or `error`), sampleable. The requirement is F7.2 in
[01](01-requirements.md). Until it exists, build per connection views from the TCP line above and
the metrics.

## Tracing (optional, OpenTelemetry)

**Not built yet.** The proxy does not export traces. This is the design:

Trace only the **setup phase** (not the byte stream): span `session.setup` with child
spans `peek`, `route.match`, `resolver.call`, `backend.connect`. The trace ID can be
carried in the PROXY v2 TLV if the backend should correlate it.

## The proxy's own health endpoints

- `GET /healthz` – the process is alive.
- `GET /readyz` – config loaded & valid, at least one listener bound, and not
  drained. Returns `draining` (503) after `POST /admin/drain`.
- `GET /metrics` – Prometheus.
- `GET /config` – plaintext view of the active snapshot (listeners + pools +
  `draining` / `active_conns`). Implemented. `GET /pools` – per-pool
  backend list with health / `state=` / active count.
- `GET /features` – every feature flag of this proxy as `{"flags": [...]}`: `name`, `value`,
  `source` (`default` | `config` | `override` | `build`), `default`, `scope`, `apply`, `override`
  (`both` | `off_only`), `protection`, `wired`, `available`, `since`, `risk`, `impact`. The controller
  serves the same shape for its own flags.
- `GET /config/schema` and `POST /config/validate` – the JSON Schema of a config document
  (`X-Config-Schema-Version` header) and a dry-run check of a raw YAML document (`200
  {"ok":true,"schema_version":N}`, or `422 {"error":...}`; nothing is applied). Same shapes as the
  controller's, so a UI can work against a file-config proxy with no controller.
- `GET /config/file` and `PUT /config/file` – the config file of a proxy that runs from `--config`
  (`404` under `--controller`). `GET` returns the YAML with `ETag` (a hash of the real content) and
  `X-Config-Revision` (the same hash as a number the web editor keeps); `?previous=1` returns the
  copy the last write kept. **Inline secrets are masked in the body** (`settings.admin.auth_token`
  and `settings.gossip.psk` written as plain text), so a viewer reading the file does not get the
  admin token; a `PUT` of the text you were shown keeps the real values. `PUT` takes the raw YAML and
  replaces the file only if it is still the version you read: send `If-Match: <ETag>`, or
  `?base=<revision>`. A changed file answers `409 {"code":"stale"}`, a document this build refuses
  (parsed with the plugin routes merged in, as a reload does; a missing admin token too) `422`, no
  version `428`, an unwritable directory `503`. The new text and the old one are both staged as temp
  files first, so a full disk changes nothing; then the old file becomes `<file>.prev` (same
  permissions) and the new one is renamed over the config. The proxy then reloads it like any edit,
  and the answer waits up to five seconds to see the reload take it: `applied: true`, or `applied:
  false` with a note that it is saved but not confirmed (a reload that fails, a bad certificate
  path or a port in use, keeps the running config and logs why). **Off unless the proxy starts with
  `--allow-config-write`** (`403` otherwise), and that flag refuses to start without
  `settings.admin.auth_token`: the admin token can then rewrite listeners and TLS paths, not only
  backends. Reads stay on. `wayhouse-ui --proxy-url <admin URL>` (with `--proxy-token-file`, and no
  `--controller-url`) points the config editor at this: it shows and saves that file, with no
  revision history, canary stage or confirm window.
- `GET /web` – the resolved `web:` section as JSON for `wayhouse-web-sync`: `pool`,
  `listen.{http,https}`, `trusted_proxy`, `internal_bind`, and per site its `hosts` and
  `upstreams` in final form (`{addr}`, `{pool, via: "direct"}`, or `{pool, via: "wayhouse",
  local: "127.0.0.1:<port>"}` for the generated loopback listener). `via: direct` pools are
  resolved by the reader from `GET /pools`. Same bearer token and TLS as the other routes;
  `404` when the config has no `web:` section. Follows reloads. Per site it also carries the
  optional `tls` (`cert`, `key`), `upstream_tls` (`"verify"`, `"skip"` or `{"ca_file"}`) and
  `health_path`; read by [`wayhouse-web-sync`](web-proxy.md).
- `GET /sessions[?listener=&pool=&proto=tcp|udp&src=<ip>]` – plaintext list of
  every live proxied connection / UDP session: id, transport, listener, client
  (`peer=`) and local (`local=`) address, chosen `pool=` / `backend=`, and
  `age=`. Backed by a small `id → metadata` registry on the connection tracker
  (one brief lock per connection at open / close, nothing on the per-byte path).
  Point-in-time; the optional query params filter by exact `listener` / `pool`,
  transport, or source IP. Implemented.
- `POST /admin/drain` / `POST /admin/undrain` – take this instance out of / back
  into LB rotation by flipping `readyz`, without stopping the data path.
  Implemented.
- `POST /route-hint` `{src_ip, pool, ttl_sec}` – push-resolver hint (scheme C);
  applied by listeners with `route_hint: true`. Implemented.
- `PATCH /pools/{pool}/backends/{addr}` `{state: enabled|draining|disabled}` –
  set an operator backend state. Implemented. `draining` / `disabled`
  remove the backend from new-session selection (including UDP affinity)
  immediately; existing sessions keep running. Carried across a config reload by
  address. `GET /pools` shows the current `state=` per backend.

## Backend health checks

- **Active**: `tcp_connect` / `udp_probe` (send/expect bytes). Parameters:
  `interval`, `timeout`, `rise`, `fall`. Checks run in the control plane, the
  result → a new snapshot.
  An `http` kind (ping a sidecar health port) is **planned, not implemented** —
  `HealthCheckKind` only has `TcpConnect`/`UdpProbe` today; deferred until a
  real backend that exposes an HTTP health endpoint needs it.
- **Passive**: the data path reports every connect it makes for a client. A refused or timed out
  connect, a failed PROXY header write and, for UDP, an ICMP port unreachable on the upstream socket
  are failures. A successful connect, and the first reply of a UDP session, are successes. They feed
  the same counters as the active checks, so passive failures take a backend down faster than the
  next probe would.
- **Transitions**: a healthy backend turns `unhealthy` after `fall` failures in a row, and an
  unhealthy one turns `healthy` after `rise` successes in a row. A result of the opposite kind resets
  the other run. See [health checking](deep-dive/topics/health-checking.md).

## Graceful draining & deployments

Flow for swapping a backend without dropping players:

1. Register the new backend (`POST /pools/{p}/backends`). It starts `healthy`, and the first
   check follows within one check interval.
2. Set the old backend `PATCH state=draining` → the LB assigns no new sessions there;
   a client whose resolver answer pointed at it is re-resolved once the cached
   answer expires.
3. Wait until `wayhouse_backend_active_sessions` for that backend is 0. A draining backend never
   closes a session itself, so a player who stays connected keeps it open until you decide to cut
   them off.
4. Remove the old backend.

For a **proxy instance** restart:
1. Set `readyz` to "false" (`POST /admin/drain`; `POST /admin/undrain` reverts) →
   the upstream LB/anycast takes the instance out of rotation. The data path keeps
   running; watch `active_conns` (in `GET /config`) fall.
2. Grace period: no new `accept`s, existing sessions keep running.
3. After `settings.shutdown_grace_sec` (default 30) close remaining sessions, exit
   the process.
4. `SIGINT` / `SIGTERM` triggers exactly this flow: the TCP
   accept loops and the UDP recv loops stop taking new work immediately; in-flight
   TCP connections and established UDP sessions keep running and are waited on (UDP
   sessions until they idle out); once all have finished — or the grace period
   expires — the process exits. New datagrams to a draining UDP listener are
   dropped (`wayhouse_datagrams_dropped_total{reason="draining"}`).
   A **config reload** that replaces a UDP listener behaves differently: the old
   workers close their sockets at once and their sessions end, so the kernel hashes
   every flow to the replacement group, which opens a fresh session (under the new
   config) on the client's next datagram. Nothing is dropped as `draining`, and a
   chatty client cannot hold a drain open. A listener that is removed, or whose bind
   address changed, still drains as described above.

## Multi-instance operations (HA)

Production is many identical, **independent** `wayhouse` instances across hosts / AZs /
regions, fronted by **anycast or an L4 load balancer**. No shared data-plane
state (ADR 4): lose an instance and the LB / anycast spreads its clients onto the
rest; affected sessions reconnect.

- **Config distribution**: either the file-based approach below, or the phase
  10+11 controller (see "Fleet control plane" below) — bake into the image
  (change = rolling redeploy), render the file from a store (ConfigMap /
  `consul-template` / Ansible) and let file-watch pick it up in seconds, or
  point every instance at a `wayhouse-controller` with `--controller <url>`. Either
  way the structural config is hot-reloaded; validate-before-swap keeps a bad
  config from taking an instance down (the controller rejects it at
  submission time instead, one hop earlier — see below).
- **Backend membership** comes from phase-8 discovery (`backend_sources`: DNS SRV
  / Consul / k8s Endpoints), not per-instance file edits. Every instance runs the
  same source config and converges independently; a source outage freezes the
  set at last-known-good rather than draining a pool fleet-wide.
- **Operator intent** (drain / add / remove a backend, route hints) is still
  applied per instance, either directly against that instance's admin API or
  fanned out through `wayhouse-aggregator` (see below). Without a controller it is
  **not persisted or replayed after a restart**. With one, the operator intent log
  keeps it (see "Operator intent log" below).
- **`transparent: true` needs the backend's return path through the same instance**
  that owns the connection (per-flow-consistent ECMP / anycast). PROXY protocol
  has no such constraint — prefer it when the fronting layer can rehash.
- Aggregate `/metrics` and `/pools` yourself in Prometheus for per-instance detail;
  for a single fleet-wide read/operate surface, see `wayhouse-aggregator` and
  `wayhouse-ui` below — there is still no fleet-wide metrics aggregation.

## Fleet control plane

Three additional, independent binaries. They provide the `docs/10`
`standalone`/`slave` hierarchy, intra-tier HA, adoption, staged and canary rollout, RBAC, and a
controller log for operator intent, all documented per flag in the subsections below. All three serve unauthenticated
`GET /healthz` for liveness regardless of their auth settings below.

**`GET /metrics` on the fleet binaries.** Each serves a Prometheus endpoint
(`wayhouse_http::metrics`) with `wayhouse_build_info{component,version,commit}` and the TLS handshake
counters above. It is gated like the rest of the binary's API: on `wayhouse-controller` and
`wayhouse-aggregator` by `--auth-token` (`Authorization: Bearer`, open when no token is set),
unless a dedicated `--metrics-token` (at least 16 bytes) is given: then `/metrics`
accepts only that token (not the admin token) and the token opens nothing else, so
Prometheus never holds the admin secret. `wayhouse-ui` has only `--metrics-token`, because a
scraper cannot hold the UI's browser session. A `wayhouse-ui` with a login configured and no
`--metrics-token` does not serve `/metrics` at all; an open UI (no login) serves it
open. Per-request or per-store metrics for these binaries are not built; the
per-instance proxy surface stays on each `wayhouse`.

`wayhouse-ui` also checks once a day (with up to an hour of spread) whether a newer stable
release exists. It fetches the signed `release-feed.json` from the project's GitHub release
assets (`--release-feed-url`; an empty value turns the check off, for air-gapped installs),
verifies the ML-DSA signature against the release key compiled into the binary, and shows
a dismissible note in the header and the version under Settings. The request carries no
instance identity; the server sees the protocol version header and the caller's IP address. It only reports; nothing is downloaded or installed. A
failed or badly signed feed is ignored.

### `wayhouse-controller` — structural config distribution

One `--auth-token`-gated (optional) surface, backed by an embedded `redb`
store that never forgets a revision (ADR 20):

- `POST /config` — submit a raw YAML config (the same document a `wayhouse
  --config` file would hold). Validated with the same `wayhouse_config::parse_str`
  a file reload runs; a rejected submission (`422`, JSON error body) leaves
  the current revision untouched — the revision only advances on success.
  Response body is `{"revision": N}` (the new revision only appears here, not
  as a header).
- `GET /config` — the current revision's raw text, with `X-Config-Revision`
  header. `404` before any submission.
- `GET /config/subscribe?since=<revision>` (SSE) — catch-up range then a live
  tail; `wayhouse --controller <url>` consumes this to hot-reload. A lagging
  subscriber just re-runs the catch-up query against the store — no delivery
  state kept on the writer side.
- `GET /config/revisions` — history (revision, size, whether it's `current`).
- `GET /config/revisions/{revision}` — a past revision's raw text. `GET /config`, this route and
  its `/diff` take `?redact=true`, which replaces inline `settings.admin.auth_token` and
  `settings.gossip.psk` with `[redacted]`; the console sets it for roles below admin.
- `GET /config/revisions/{revision}/diff[?against=<revision>]` — a line diff
  against `current` or another revision.
- `POST /config/rollback/{revision}` — re-submits that revision's exact bytes
  through the same validate-then-store path `POST /config` uses; rollback
  never rewrites history, it creates a new revision with old content. Once a
  newer revision has been promoted for everyone, an older revision loses its
  plaintext `settings.admin.auth_token` and `settings.gossip.psk` (they read
  `[redacted]`); rolling back to such a revision answers `409`, so submit the
  config with the secret again. The fallback of a live trial keeps its secrets
  until the trial ends, and so does the newest promoted revision of each config
  schema (an older proxy still has a config it can parse). Freed disk pages, backups and replicas that have not
  upgraded are out of reach: rotate any secret that was ever stored in plain text.
- `POST /config[?confirm_within=<secs>]`, `GET /config/pending`,
  `POST /config/confirm/{revision}`, `POST /config/revert` — **confirm and
  revert**, the guard against locking yourself out. A revision submitted with
  `confirm_within` (10 to 600 seconds) is applied on trial: the controller
  records the revision to fall back to and a deadline, and unless
  `POST /config/confirm/{revision}` arrives first it re-submits the previous
  revision's bytes as a new revision (history is kept; the actor of that
  revision is `auto-revert`). Without `confirm_within` a window of 60 seconds
  starts by itself when the diff changes `settings.admin.listen`,
  `settings.admin.auth_token`, `settings.admin.tls`, `settings.gossip`, or a
  listener on the admin port; `confirm_within=0` opts out whatever the diff (for
  automation that moves those settings on purpose). The first revision, a
  canary revision (it reaches one group) and a revert never start a window;
  `POST /config/promote/{revision}[?confirm_within=<secs>]` does, by the same
  rules, because that is the moment a canary reaches the whole fleet. `GET /config/pending`
  answers `{pending, now_ms, auto_confirm_secs, risks}`: `pending` is `null` or
  `{revision, revert_to, deadline_ms, reasons, remaining_ms}`, `reasons` are ids
  from `risks` (the list of what counts as risky, with text), and `now_ms` is
  the controller's clock, so every operator's page shows the same countdown and a
  closed browser tab changes nothing. `POST /config/revert` ends the trial
  at once; both it and confirm answer `409` when nothing (or another revision)
  is on trial. A newer promoted revision retires the trial without reverting; a canary
  revision submitted meanwhile does not. The
  revert runs on the leader under HA and picks up a window the previous
  leader opened; a restarted controller resumes from the stored deadline and
  reverts at once when it passed while the controller was down. The deadline is
  the proposing controller's clock, so HA controllers need clocks within a
  second or so of each other. A listener on the UI port is not detected (the
  controller does not know it): pass `confirm_within`.

A `wayhouse` instance opts in with `--controller <url>` (+ `--controller-token` if
the controller requires one) **instead of** `--config <file>` — the two are
mutually exclusive. On a controller outage `wayhouse` keeps running its
last-applied config and retries the subscribe connection with capped
exponential backoff (500ms → 30s); nothing about the data path pauses.

**Role**: `--role standalone` (default) is everything
above unchanged. `--role slave --parent-url <url> [--parent-token-file <path>]`
makes this controller a relay: it never accepts a write of its own (`POST
/config` and `POST /config/rollback/*` both `403`, `"this controller is a
slave tier..."`) and instead seeds from the parent's `GET /config` at
startup, then holds a `GET /config/subscribe` connection to the parent and
re-lands every revision it receives in its own store (its own local revision
numbers — not required to match the parent's, only the config text is
shared). A `wayhouse` instance, or a further `slave` tier, points at *this*
controller exactly as it would at a `standalone` one — the relay is
transparent below this tier. Losing the parent freezes this tier on
last-known-good with the same reconnect-with-backoff behavior `wayhouse`'s own
`--controller` client has; it never promotes itself to `standalone`.

**Operator intent log**: alongside `/config*`, every
`wayhouse-controller` also serves `POST /intent` and `GET /intent/subscribe`, a
second `redb`-backed revision log (its own `<data_dir>/intent` database)
covering the **pool-scoped** phase-5 admin verbs — backend add
(`{"op":"backend_add","pool":...,"addr":...}`), backend remove
(`backend_remove`), backend admin state (`backend_patch`, `state` one of
`enabled`/`draining`/`disabled`), and route-hint (`route_hint`,
`{"src_ip":...,"pool":...,"ttl_sec":...}`, default `ttl_sec` 30). `POST
/intent` validates the op's shape (addr/IP parse, known state) before
accepting it — there's no `wayhouse_config::validate()` equivalent for a bare op,
so this is that check, one hop earlier than broadcasting it. A `wayhouse`
instance running with `--controller` automatically also subscribes to
`/intent/subscribe` and applies every op it receives through the same
`RuntimeHandle` calls the admin API's own handlers use — an intent op is a
new *source* for an existing mutation, never a new code path. **Not part of
this log**: whole-instance drain/undrain (targets one instance, not "every
instance with pool X" — use the aggregator's targeted fan-out or the
instance's own `/admin/drain`) and resolver pins (still open, `docs/01`).
The `slave`-role write gate applies to `/intent` too, and
a `slave` tier also relays the intent log from its parent, the same way it
relays config — a `slave` controller now holds a full copy of both of its
parent's logs while still never originating either one itself.

**Intra-tier HA**: `--ha-node-id <id>` + `--ha-peers
id=host:port,...` (identical on every replica; an entry may instead be
`id=https://host[:port]`, see docs/12 "HA replicas over TLS") turn a `standalone` tier into
an `N`-node Raft group (embedded `openraft`) replicating both the config and
intent logs together. `POST /config` and `POST /intent` propose a Raft entry
and only return once it's committed; a replica that isn't the current leader
transparently forwards the request to whichever one is (never a redirect —
every existing client stays unaware HA exists). Reads (`GET
/config`/`/config/subscribe`/`/intent/subscribe`/etc.) are served by
whichever replica gets the request, straight from its own local copy — not
a linearizable read, a deliberate relaxation justified in `docs/10`
"Intra-tier HA (design)". `--ha-token` gates the new peer-only `/raft/*`
routes (`append`, `vote`, `snapshot`) — a separate secret from
`--auth-token`. **HA combines with `--role slave`**: only the
Raft leader subscribes to the parent and proposes each relayed revision into
the group; the relay cursor (the highest parent revision absorbed, one per
log) is replicated with the log, so a newly elected leader resumes where the
group left off and a duplicate proposal is skipped. Start every replica with
the same `--role slave --parent-url ...`. `POST /admin/adopt` is refused on an
HA controller (the role is a per-node setting).

**Staged / canary rollout**: `POST /config?stage=canary
&group=<name>` submits a revision visible only to a subscriber reporting
that group; a plain `POST /config` (no `stage`) is unaffected — immediately
visible to everyone, exactly as before this feature existed. `GET
/config?group=<name>` and `GET /config/subscribe?since=<revision>&group=
<name>` show what's visible to that group: the highest revision that's
either promoted or staged to it. `POST /config/promote/{revision}` makes an
existing revision visible to everyone (`404` if it doesn't exist) — this is
the one operation that changes an existing revision rather than creating a
new one. `GET /config/revisions` gained `promoted`/`canary_groups` fields
per entry. One group per submission. Not available for
`/intent` (config only). **A proxy cannot yet report a group**: `wayhouse --controller` does not send
`&group=` when it subscribes, so today a canary revision reaches no proxy until it is promoted. See
"Staged / canary rollout (design)" in [10](10-distributed-control-plane.md).

**Adoption**: `POST /admin/adopt
{"parent_url":"...","parent_token":"..."}` flips a running `standalone`
tier to `slave` without a restart. Refused with `409` unless this tier's
config *and* intent stores are both still empty (a tier with existing
history must be replaced by a fresh one to join a hierarchy, per `docs/10`
"Adoption") or it's already a slave. On success, seeds from the new
parent's current config and starts relaying both logs, exactly like a
`--role slave` boot — the response body's `seeded_config_revision` is the
parent's revision number seeded from (`null` if the parent's config log was
empty at that moment, or the parent did not answer within 10 s; the tier then
seeds as soon as it does). A `parent_token` with a plain `http://` parent beyond
loopback is refused with `400`, unless the controller runs with
`--allow-insecure-controller`. Same `--auth-token` gate as `/config*`/`/intent*`.

### `wayhouse-aggregator` — fleet reads and operational fan-out

One `--auth-token`-gated (optional) surface fed by every instance's own push,
plus a `--instance-token` this aggregator presents going back out to each
instance's admin API (a separate secret from `--auth-token` — one gates calls
in, the other authenticates calls out):

**Hierarchy**: `--parent-url` (+ `--tier-name`, required;
`--parent-token`; `--parent-push-interval-sec`, default 10) makes this tier
also push its own merged view — every instance it currently knows,
individually, with its name rewritten `"{tier_name}/{instance}"` — up to a
parent aggregator's `POST /ingest`, on the same interval shape `wayhouse`'s own
`--aggregator` push uses. A parent needs no configuration to accept this: a
child aggregator's push looks exactly like a proxy's own push, just under a
namespaced instance name, so it shows up in the parent's `/fleet/*` views
with no special-casing. Namespacing only affects what's pushed upward — this
tier's own local `/fleet/*` view and `admin_url`-based fan-out still use the
un-namespaced names.

- `POST /ingest` — an instance's periodic self-reported summary (pool/backend
  health + admin state, session *counts*, its own `admin_url`). Latest-write-wins,
  **never persisted** — every fact here is a proxy's own state, re-pushed on
  the next tick, so restarting the aggregator loses nothing durable.
- `GET /fleet/pools` / `/fleet/sessions` — every known instance's ingested
  summary, each entry carrying `last_seen_ms_ago`.
- `GET /fleet/healthz` — per-instance staleness (`stale` past 30s, ~3x `wayhouse`'s
  default 10s push interval) and the product `version` each instance runs (empty from
  a build that predates the field). The UI backend checks a registry sniffer's
  `min_proxy` against these versions on install and update.
- `GET /fleet/nodes` — the node list, filtered, sorted, grouped and paged on the
  server so a large fleet never travels whole. Query: `page` (from 1), `size`
  (1 to 200, default 25), `sort` (`instance`, `state`, `region`, `sessions`,
  `version`; ties break by instance), `dir` (`asc`, `desc`), `group_by=region`,
  and the filters `q` (case-insensitive text over instance, region, group,
  version and `key=value` tags), `state` (`ok`, `degraded`, `stale`), `region`
  and `tag` (`key` or `key=value`, repeatable, all must match). Answers
  `{items, total, page, size, rollup, groups?}`: `total` and `rollup` (`nodes`,
  `degraded`, `stale`, `sessions`) cover the whole selection, not the page;
  with `group_by=region` the list is ordered by region (regionless nodes last)
  and `groups` carries one rollup per region. A node is `stale` after 30 s of
  silence, `degraded` while any backend is unhealthy. Sorting by `state` puts the
  worst first. `POST /fleet/nodes/resolve` takes the same filters (paging keys
  are ignored) and answers `{count, instances}`, so a bulk action can show how many
  nodes it will touch before the operator confirms. `GET /fleet/nodes/{instance}/pools`
  answers one node's `{instance, last_seen_ms_ago, pools, group}` (`404` for a node that never
  pushed), which is what the UI's node inspector reads; the UI serves it as `GET
  /api/fleet/nodes/{instance}/pools`. Read-only.
- Region and tags are what an instance reports: `wayhouse --region eu-west --tag
  env=prod --tag gpu=a100` (at most 16 tags; keys are lowercase letters, digits,
  `.`, `_`, `-`; values and the region use letters, digits and `. _ - : / @ +`, at
  most 64 characters). An invalid label stops the proxy at startup, and the
  aggregator refuses a push that carries one. The aggregator keeps nothing of its
  own, so a replica swap loses nothing that the next push does not bring back.
- Public addresses: `--public-addr <ip>` (repeatable, at most 8) declares the IP addresses players
  reach this instance on. A node behind NAT cannot discover them, so they are declared, never
  guessed. With `--controller` (or `--plugin-overlay-url`) the proxy also reports itself to the
  controller as a **node**: its instance name (`--aggregator-instance`, else the host name),
  region, tags, public addresses and whether it is ready or drained, at least every 15 seconds in
  the `node` part of `POST /backend-health`. The leader keeps those reports in memory (256 nodes
  at most, a silent node for 10 minutes) and counts a node down after 45 seconds without a report,
  or when it is not ready or drained. This is the feed a DNS steering plugin reads. Give each proxy
  its own `--aggregator-instance` and keep it across restarts: two proxies with one name overwrite
  each other, and a proxy that returns under a new name has to wait out the plugin's hold-down.
  The systemd unit ships the name `solo`, so change it when you copy the unit to a second machine. Every proxy that reports to a controller sends the
  `node` part, with or without `--public-addr`, so a proxy now reports every 15 seconds instead of
  every 60. Node names are not verified: every holder of the proxy token is trusted like any fleet
  member. When the board is full, a new name replaces the longest-silent node that is already down,
  and is refused only if every node is up.
- Operator tags: an operator can add tags to any node in the UI (`PUT` and `DELETE
  /api/fleet/nodes/{instance}/tags`, body `{"tags": {"rack": "r12"}}`, operator role). They are
  kept in the controller, replicated under HA (see [stored UI data](ui-data.md)), so the
  aggregator stays stateless. The UI backend sends them with each list query: `GET
  /api/fleet/nodes` and `POST /api/fleet/nodes/resolve` ask the aggregator's `POST
  /fleet/nodes/query` and `POST /fleet/nodes/resolve` with a body `{"operator_tags":
  {"<instance>": {"key": "value"}}}` (the same rules as declared tags; tags for an unknown
  instance are ignored). An operator tag wins over a declared tag of the same key, filters and
  `q` see the merged tags, and each item lists the operator's part as `operator_tags`. A node's
  declared tag cannot be removed by an operator, only overridden. If the controller does not
  answer, the list is served from declared tags and the reply carries `X-Operator-Tags:
  unavailable`; `resolve` answers `502` instead, so a bulk action never acts on a set the
  operator did not see. With no controller configured there are no operator tags and the PUT
  answers `503`. The PUT replaces the whole set and the API has no merge, so the UI builds each
  one from a fresh read of the node right before sending: a tag another operator added a moment
  earlier is kept, while two saves in the same instant are still last-write-wins. Tags of nodes that went away stay until an operator removes them:
  `POST /api/fleet/node-tags/prune` lists the tagged nodes the aggregator does not list; sent again
  with `{"names": [...]}` from that list it deletes those (see [stored UI data](ui-data.md)).
- `GET /fleet/features` — how each feature flag stands across the fleet, from the flags every
  proxy reports in its push: per flag the number of nodes with it on, off or not in their build,
  and the (first 50) node names that run it off or by override. `reporting` of `total` nodes is how
  many reported at all (an older build reports none). Each instance in the `GET /fleet/subscribe` feed also carries
  `config_revision`, the controller revision it applies (absent for a proxy that reads a file).
- `GET /fleet/stats?range=5m|15m|1h` (default `15m`) — fleet rates and gauges
  from a rolling in-memory history: one-minute points, an hour deep, aggregates
  only (fleet, per listener, per pool, per region; never per node). Proxies push
  cumulative per-listener counters (accepted, blocked, bytes per direction, UDP
  packets) and the aggregator adds the differences to the minute buckets: a
  counter that drops is read as a restart, a gap between pushes is spread over the
  minutes it spans. Pool backend counts and session counts are sampled once per
  instance per minute. The last point is the open minute (`partial: true`, rates
  over the time up to the newest push; its gauges are a partial sum of the instances that have pushed this minute). `range` is a span of time: minutes with no push are absent, and a minute only a gap reached has `null` session counts. Each series carries `resolution_sec` and
  `last_sample_ms` for freshness, and `generated_at_ms` is on the response.
  TCP bytes are counted, UDP is counted in packets. Not persisted: a restart or a
  replica swap starts the charts empty, and replicas each see only the pushes they
  receive. The extra payload is about 130 bytes per listener per push (about 1.2 KB
  for ten listeners, next to about 4.3 KB for ten five-backend pools).
- `GET /fleet/subscribe` (SSE) — the same summaries, pushed on change
  (debounced 150ms so a burst of near-simultaneous instance pushes collapses
  into one resend, not one per push).
- `POST /fleet/instances/{instance}/drain` / `/undrain` — targeted fan-out to
  that instance's own `POST /admin/drain`/`/admin/undrain`; `404` if the
  instance isn't known.
- `POST /fleet/pools/{pool}/backends` — broadcast to every known instance's
  own `POST /pools/{pool}/backends`.
- `PATCH` / `DELETE /fleet/pools/{pool}/backends/{addr}` — broadcast to every
  instance's own `PATCH`/`DELETE /pools/{pool}/backends/{addr}`.
- `POST /fleet/route-hint` — broadcast to every instance's own
  `POST /route-hint`.

Every broadcast response is `{"results": [{"instance", "status", "error", "detail"?}, ...]}`
— one entry per known instance, `status: null` (not a failed request) for one
that couldn't be reached; an instance that refuses (non-2xx) also carries
`detail`, the first 200 bytes of its reply; a broadcast never fails or blocks on one bad
instance. A `wayhouse` instance opts in with `--aggregator <url>` (+
`--aggregator-token`, `--aggregator-instance`, `--aggregator-interval-sec`,
default 10s, and `--aggregator-admin-url`, the base URL the aggregator should
fan out to when `http(s)://<settings.admin.listen>` is not reachable from it,
e.g. in a container, behind NAT or a TLS terminator) — independent of `--controller`, pushing state and pulling
config are unrelated axes.

### `wayhouse-ui` — the operator dashboard's BFF

A dedicated process holding both the controller's and the aggregator's own
bearer tokens on the operator's behalf; the browser only ever holds a session
cookie (`POST /ui/login`/`/ui/logout`, `GET /ui/session`), never a bearer
token. Everything else is a thin, header-preserving proxy:
`/api/fleet/*` → the `wayhouse-aggregator` routes above (`--aggregator-url`/
`--aggregator-token`), `/api/config*` → the `wayhouse-controller` routes above
(`--controller-url`/`--controller-token`), and `GET /ws/fleet` — a browser
WebSocket fed by one shared subscription to the aggregator's
`/fleet/subscribe` (one aggregator connection total, fanned out to every
connected browser, not one per tab). An open socket does not outlive its
session: it re-checks the session every 30 s and before each outgoing message,
and closes with code 1008 after logout, idle timeout, max age or eviction (the
check doesn't count as activity, so a tab left open still idles out). `--static-dir` (default
`crates/wayhouse-ui/web/dist`, built by `make ui`) serves the React/Vite/TS
frontend as a fallback under whatever the API routes above don't claim — it's
the one process, one port an operator's browser ever talks to. Either proxy
target is optional; fleet reads/config actions 503 cleanly if the
corresponding `--*-url` was never given.

**RBAC and audit**:
two login modes, mutually exclusive.

- **`--ui-password-file <path>`** (legacy) — one
  shared secret, `POST /ui/login {"password":"..."}`, every session
  implicitly `admin`.
- **`--users-file <path>`** — multi-operator accounts, a YAML list of
  `{username, password_hash, role}` (`role` one of `viewer`/`operator`/
  `admin`); login is `POST /ui/login {"username":"...","password":"..."}`.
  `password_hash` is an argon2 PHC string — `wayhouse-ui --hash-password` reads a
  password from stdin and prints one, the intended way to populate an entry
  (never put a plaintext password in the file).

With neither flag, the UI is fully open and every session is implicitly
`admin` — same posture every other optional-auth surface in this fleet has. By default
open mode is loopback-only; `--insecure-no-auth` permits a non-loopback `--listen` with no
login (and logs a warning). The UI guards the operator's own browser against other sites:
a state-changing request or WebSocket upgrade is refused (`403`) when `Sec-Fetch-Site`
is `cross-site` or `same-site`, or, when the browser sends no `Sec-Fetch-Site`, when
`Origin` is `null` or names another host; in open mode every request's `Host` must also
be a loopback name or address (against DNS rebinding; this `Host` check applies only when the
UI listens on loopback). Requests without those headers
(curl, scripts) pass. Names the UI forwards to the aggregator or controller (backend,
pool, sniffer) are percent-encoded to stay one path segment, and `.` / `..` are refused.

Sessions expire: `--session-idle-timeout-secs` (default 1800) and
`--session-max-age-secs` (default 43200, also the cookie's `Max-Age`), with at
most `--max-sessions` (default 1000) held at once. `POST /ui/login` is
rate-limited per client address (a burst of 10, then one attempt per 3 s) and
slowed per username and client address: every attempt at a name from one address
delays the next one from that address by 100 ms, doubling to a 5 s cap, and a
successful login clears it. Too-early attempts get `429` + `Retry-After`. Because the
delay is per address, someone hammering your username cannot keep you out from a
different address. Attempts at one name from all addresses together are held to a
burst of 10, then one per 3 s, so a guesser spread over many addresses still gets at
most one try per 3 s per name. An IPv6 /64 counts as one address, so rotating inside it
does not help. Behind a reverse proxy every client has the proxy's
address, so pass `--trusted-proxy <proxy address or CIDR block>` (repeat or comma-separate for several):
requests from those addresses are throttled under the client in the right-most
`X-Forwarded-For` entry that is not itself a trusted proxy. Without the flag the header is
ignored, because any client could spoof it. A bare address trusts exactly that address (never its /64); a block such as `10.0.0.0/8` or `fd00::/8` trusts everything inside it, and `/0` is refused. Keep blocks as narrow as the proxies' own subnet: anyone inside a trusted block can name the address they are throttled under, so a block wider than a /16 (IPv4) or /48 (IPv6) logs a warning at startup. An `X-Forwarded-For` entry written as `ip:port` is not understood, so such a request is throttled under the proxy's address. The delay
is kept in memory on each controller replica (a restart or another replica
starts fresh), and names share a fixed set of 1024 slots, so it neither leaks
which accounts exist nor grows with attacker-chosen names.

Three roles gate three route groups: `viewer` (every `GET` — fleet reads,
config/revision reads/diffs, `GET /ws/fleet`), `operator` (+ the phase-5
intent verbs — drain/undrain, backend add/patch/delete, route-hint),
`admin` (+ config submit/rollback/promote). A session below a route's
minimum role gets `403` (distinct from `401`, which means no valid session
at all).

**Audit**: every write `wayhouse-ui` proxies carries an `X-Actor: <username>`
header (`--ui-password` mode never sets it — there's no per-session
identity there). `wayhouse-controller` records it per revision — `GET
/config/revisions`' new `actor` field is the durable half of this audit
trail. `wayhouse-aggregator` logs `(instance/pool, actor, verb)` via `tracing`
for the fan-out verbs and forwards the header on to each instance — a
convenience, not a durable record (this aggregator holds no durable state
by design).

### Feature flags: what to flip when

A flag is a switch for one capability; the config sets it, an override is the emergency
exception on top (see [05-configuration.md](05-configuration.md)). In the
UI, **Configure > Features** shows each flag with its value, where the value comes from, what
turning it off costs, and (with more than one node reporting) which nodes run it off or
without the code. Everything below works the same on a single instance. The examples use the
controller directly; they are valid in fish and bash (`$TOKEN` is the controller's
`--auth-token`, `$CTL` its address, `$AGG` and `$AGG_TOKEN` the aggregator's address and its own `--auth-token`).

| Symptom | Flip | Cost of flipping | Ends |
|---|---|---|---|
| Players land on the wrong pool after a sniffer change | `sniffers` off | Routes with `sniffer:` never match; rejects stop dropping connections | Always has an end time (at most 7 days) |
| A bad deploy of an ACL, country list or limit locks real players out | `acl`, `geo`, `rate_limit` or `per_source` off | That protection is gone for new connections | Always has an end time (at most 7 days) |
| A plugin's ports must stop taking customers | `port_routes` off | Those listeners are removed; TCP sessions already open continue | Until cleared (it can only be turned off) |
| Backend verdicts from other regions are wrong | `gossip_verdicts` off | Each proxy judges backends by its own checks | Until cleared |
| A plugin webhook is being abused | `plugin_webhooks` off | The webhook listener answers 503; plugin ticks go on | Until cleared |
| Certificate orders keep failing and you want them to stop | `acme_issuance` off | No new orders or renewals; served certificates keep working until they expire | Until cleared |
| Nobody should change backends, sniffers or route hints right now | `admin_write.backends`, `.sniffer_upload`, `.route_hint` off | Those write routes answer 403; reads and drain stay open | Until cleared |

Turn a flag off for an hour, with the reason that is recorded next to your name:

```
curl -sS -X PUT "$CTL/features/overrides/acl" -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" -d '{"value": false, "reason": "false positives after the 14:00 deploy", "ttl_secs": 3600}'
```

See what is overridden, then clear it:

```
curl -sS "$CTL/features/overrides" -H "Authorization: Bearer $TOKEN"
curl -sS -X DELETE "$CTL/features/overrides/acl" -H "Authorization: Bearer $TOKEN"
```

The fleet view, for "which nodes are off":

```
curl -sS "$AGG/fleet/features" -H "Authorization: Bearer $AGG_TOKEN"
```

Things to know before relying on it:

- Proxies pick an override up within about 15 seconds and keep the last one when the controller
  is unreachable; an expired one is dropped by the proxy itself.
- Turning a flag off does not touch connections that are already open (the table says where that
  differs). It never restarts anything.
- An override survives a config change. Clear it, or let it end, to go back to the config value.
- A node whose build lacks the code behind a flag reports it as not available; no override can
  switch it on.
- Every set and clear writes a `warn` audit line on the controller with the flag, value, reason,
  end time and actor.

### Cluster secrets (the admin token and the gossip key)

`settings.admin.auth_token` and `settings.gossip.psk` can be `{ secret: <name> }` instead of the
value (see [05-configuration.md](05-configuration.md)). The values live in the controller, sealed
with XChaCha20-Poly1305 under the controller's key file (`--secret-key-file`, the same keyring
plugin secrets use); only ciphertext is stored, replicated and put in Raft snapshots, and no log
line prints a value. A config revision holds the name only.

- `PUT /secrets/{name}` with `{"value": "..."}` seals and stores a secret (`409` without a key,
  `400` for a bad name or a value outside 8 to 4096 bytes). Under HA the sealed entry reaches the
  leader over the peer channel, so the request that carried the value is never forwarded.
- `GET /secrets` lists names with the key id, time and actor; never a value or ciphertext.
- `DELETE /secrets/{name}` removes one (and, under HA, asks Raft to purge the superseded log; a replacing `PUT` does not purge, the old ciphertext leaves the log with normal compaction).
- The UI has the same three calls under Settings, Secrets (admin role), and a "Move to secret store" button under a plaintext secret field in the config form. Values are write-only there too.
- `POST /secrets/rewrap` re-encrypts every secret under the active key (step 2 of a key rotation; refuses until every member holds it; answers `{rewrapped, skipped, unreadable, active_key_id}`, idempotent). Remove the old key only once `GET /secrets` shows the active `key_id` on every secret.
- Every cluster secret carries a **revision** (`rev`, listed by `GET /secrets`), which is part of what its authentication tag covers: a ciphertext cannot be relabelled as a newer one. A `PUT` moves the revision forward (it follows the clock, so a name that is deleted and set again never goes back), and a stale or racing `PUT` is refused with 409. A proxy or agent that fetches a secret remembers the highest revision it has opened (raised only after the blob authenticated) and refuses an older one, and refuses a blob with no revision at all, so a controller cannot bring back a token or key that was rotated away; a secret from before revisions needs `POST /secrets/rewrap` once. That memory is in process: after a restart the proxy starts empty, so a hostile controller could roll it back once per restart (a restart is also what ends the overlap of a leaked value). Revisions follow the controller's clock when it is ahead of the last one, so a clock set back past a revision a proxy still remembers makes that proxy refuse the secret (as a rollback) until the clock catches up or the proxy restarts. A lagging HA replica that seals against an older revision gets a 409 `stale` and the same request succeeds when sent again. `POST /secrets/rewrap` seals any secret that has no revision (made before revisions existed) again with one, even when it is under the active key. A proxy's own `--secrets-file` store (`--secret-set`) writes revisions the same way. Plugin secrets and ACME keys are opened by the controller that holds them and carry no revision.
- `GET /secrets/{name}/sealed` returns the ciphertext a proxy opens with its own key file.

Every call is audited with a `warn` line (secret name, key id, actor). A controller with a key
refuses to listen on plain HTTP on a non-loopback address unless `--allow-insecure-secrets` is
given, because the `PUT` body is the value. To rotate: `PUT` the new value, then send each
proxy that uses it `SIGHUP` (the admin token and gossip key are swapped in place; the old value
works for 5 minutes (the gossip key for 10), see `docs/05` Secrets). During a rolling upgrade
of an HA tier, upgrade every controller before the first `PUT`.

### Fronting layer: anycast vs. L4 load balancer

| | **BGP anycast** (same VIP announced from every site) | **L4 LB / NLB** (per-region VIP, flow hashing) |
|---|---|---|
| Client → nearest site | routing decides; no extra hop | DNS / GeoDNS picks the region; one LB hop |
| Instance loss | BGP withdraw (hold-timer seconds); flows rehash to another instance | LB health check fails (1–3 intervals); flows rehash |
| Flow stability | ECMP must be **per-flow consistent** (resilient hashing) or TCP breaks on any member change | LB provides this; UDP needs "sticky" / per-flow tables |
| `transparent: true` | works only if replies return via the same instance — usually means anycast for the return path too, or SNAT | works if the LB is DSR or the backend routes replies back through the LB/instance |
| Best for | UDP-heavy, latency-critical, multi-region | single region, TCP, teams already running an NLB |

Rules of thumb: prefer **PROXY protocol over `transparent`** whenever the fronting
layer may rehash a live flow (anycast reconvergence, LB scaling) — a rehashed TCP
flow that lands on a new instance is a reconnect either way, but PROXY protocol
keeps client-IP preservation working without a symmetric return path. Keep UDP
idle timeouts short (tens of seconds) so a moved client re-establishes quickly.

### Capacity planning per instance

Size an instance by the **scarcest** of:

- **New-session rate.** Each new TCP connection / UDP session does one
  `Pool::acquire`, one upstream `connect(2)`, one task spawn (see the latency
  ledger, [latency-ledger.md](latency-ledger.md)). Load-test with `wayhouse-bench --connections` and
  `tcpkali`; set `settings.limits.max_new_sessions_per_sec` to ~70 % of the
  measured knee and alert before it.
- **Concurrent sessions / FDs.** ~1 FD per client + 1 per upstream, plus the
  per-session buffers (2×64 KB UDP, 2×32 KB TCP). Set `max_connections` /
  `max_udp_sessions` under the file-descriptor `ulimit` with headroom; watch
  `wayhouse_fd_open` against `wayhouse_fd_limit`.
- **Bandwidth.** Single-stream throughput is near line rate (the pump is a
  buffered copy); the limit is NIC / softirq. Spread interrupts (RSS) and run
  `workers` = cores.
- **Headroom for failover.** With N instances behind the fronting layer, plan so
  any single instance loss leaves the rest below ~75 % on every axis above.

### Dashboards & alerts

Per-instance panels: `wayhouse_active_connections` / `wayhouse_active_udp_sessions`,
`wayhouse_listener_connections_total` rate by `result`, `wayhouse_bytes_total` rate,
`wayhouse_connection_duration_seconds` p50/p99, `wayhouse_fd_open` vs. `wayhouse_fd_limit`.
(No worker-level busy-ratio panel yet — that metric is planned, not
implemented; see above.)
Fleet roll-ups: `sum by (pool) (wayhouse_pool_backends{state="healthy"})`,
`sum(rate(wayhouse_filter_blocked_total[5m])) by (filter)`,
`sum(rate(wayhouse_discovery_refresh_total{result!="ok"}[15m])) by (pool,kind)`.

Alerts (in addition to the list below):

- `wayhouse_discovery_refresh_total{result!="ok"}` continuously for > 3 refresh
  intervals on a pool → the source is down and the pool is frozen at
  last-known-good.
- `wayhouse_discovery_backends` drops > 50 % between scrapes → a bad discovery result;
  cross-check against `wayhouse_pool_backends{state="healthy"}`.
- `count(up{job="wayhouse"}) < N_expected` → an instance is gone; confirm the fronting
  layer took its VIP / member out.
- `wayhouse_config_version` stale (not advancing) across a rollout → file-watch or
  SIGHUP not reaching that instance.

The v2 distributed control plane
([10-distributed-control-plane.md](10-distributed-control-plane.md)) removes the
"fan it out yourself" / "re-apply after restart" caveats and adds a single fleet
view + web UI.

## Capacity planning / alerts

- **Latency budget (NFR N1/N2):** `make bench` (`crates/wayhouse-bench`, `latency`
  mode) measures the proxy's *added* p50/p99 request→response latency on a
  single host and reports `PASS`/`MISS` vs. `< 0.5 ms` / `< 2 ms`. Run it
  before/after a change to catch per-connection overhead regressions.
- **Concurrency ramp (partial N1/N2-under-load, informational for N4/N5):**
  `cargo run --release -p wayhouse-bench -- --mode concurrency` spawns the real
  `wayhouse` binary as a separate process and ramps a real held-open connection
  count through it (`--steps`), reporting the proxy child's own RSS/fd count
  and added-latency percentiles at each step — see
  `crates/wayhouse-bench/README.md`. Reaches tens of thousands of connections on
  one host (capped by the client's ephemeral-port range), not the full
  500k/1M N4/N5 targets, and says nothing about N3 (loopback bandwidth
  exceeds the 20 Gbit/s target, so it can't be validated locally) or N9 (real
  HA). Aggregate throughput (N3), the full 500k conns / 1M sessions (N4/N5)
  and HA (N9) still need dedicated hardware, multiple hosts, and a real load
  generator (`tcpkali`, `wrk2`, `iperf3`).
- A reference Grafana dashboard and Prometheus rules covering these live in [`deploy/observability/`](../deploy/observability/README.md).
- Alert: `wayhouse_pool_backends{state="healthy"} < N_min` per pool.
- Alert: `wayhouse_datagrams_dropped_total` rate > 0 (buffers too small / overload).
- Alert: `wayhouse_resolver_requests_total{result!="ok"}` share > 1%.
- Alert: `wayhouse_fd_open / wayhouse_fd_limit > 0.8`.
- Once built (see "Planned / not yet built" above): worker-busy-ratio and
  session-setup-latency alerts.
