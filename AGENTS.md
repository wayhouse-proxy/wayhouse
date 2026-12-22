# AGENTS.md

Guidance for any AI coding agent working in this repository, following the
[agents.md](https://agents.md) convention.
Humans: start with [`CONTRIBUTING.md`](.github/CONTRIBUTING.md); this file is the agent working agreement
and the full command table.

Tool-specific entry points (e.g. `CLAUDE.md`) are thin pointers to this file — keep
the guidance here, not in them.

---

## Start here (every session)

1. Read [`HANDOVER.md`](HANDOVER.md) — current state, locked decisions, and the plan
   for the next slice.
2. Run `make check` once to confirm a green baseline (fmt + clippy `-D warnings` +
   tests) before changing anything.
3. Skim the relevant `docs/` chapter before any structural change (design is the
   source of truth there, not the code).

---

## What this is

> **Sniffers vs plugins.** *Sniffers* are the WASM protocol/hostname sniffer modules; the
> official ones live in
> [`wayhouse-proxy/sniffers`](https://github.com/wayhouse-proxy/sniffers) (this repository
> keeps only the ABI crate, `crates/wayhouse-sniffer-abi/`, and pins their releases in `.github/pins/sniffers.lock`
> for the e2e tests). *Plugins* are
> integrations with other systems (e.g. the Pelican panel) and live in
> [`wayhouse-proxy/plugins`](https://github.com/wayhouse-proxy/plugins); design:
> plugin system and
> automation hooks.

A **game-agnostic game server reverse proxy**: one entry point in front of arbitrary
game servers, forwarding TCP (and later UDP) transparently to backend pools without
knowing the game protocol. Written in Rust on `tokio`.

The full design lives in [`docs/`](docs/) — read [`docs/00-overview.md`](docs/00-overview.md)
and [`docs/02-architecture.md`](docs/02-architecture.md) before making structural
changes. Current progress and the next step are in [`HANDOVER.md`](HANDOVER.md).

---

## Repository layout

```
Cargo.toml                  workspace (resolver 2, edition 2021)
rust-toolchain.toml         pins stable
Makefile                    make check / test / run / fmt / lint
docs/                       the plan (00–12) — source of truth for design
deploy/                     reference Dockerfile (5 targets), compose demo, k8s manifests, smoke.sh (docs/12), config.example.yaml (annotated reference config)
crates/
  wayhouse-config/               YAML config: raw types, validation, resolved `Config`
    src/                     lib.rs (entry points + re-exports), schema.rs (raw YAML types), validate.rs (`validate()`; tests in validate/tests.rs), parse.rs (value parsers), resolved.rs (validated `Config` & friends), cidr.rs (`Cidr`/`CidrSet`/`Acl`/`GeoAcl`), matcher.rs (`Matcher`, `extract_sni`), keys.rs (`base64_decode_32`)
    fuzz/                    cargo-fuzz harnesses (extract_sni / route_match / parse_config) — standalone workspace
  wayhouse-core/                 data plane
    snapshot.rs            immutable `Snapshot` (listeners + pools + sources + resolvers) behind ArcSwap
    pool.rs                 `Pool`, `Backend` (health + active count + AdminState), `BackendGuard`
    listener.rs             TCP accept loop (one task per worker, SO_REUSEPORT)
    listener_udp.rs         UDP recv loop + worker-local session table + reply pump
    listeners.rs            `ListenerManager` — runtime listener add/remove/rebind, reconciled by name on reload
    proxy.rs                per-connection byte pump (+ PROXY protocol header write)
    proxy_protocol.rs       PROXY protocol v1/v2 header encoder (write-only)
    sniff.rs                sniffer API seam (trait + ArcSwap-backed registry) — no built-in sniffers; game protocol parsing loads as sniffers (Phase 9)
    resolver.rs             external resolver seam: trait Resolver + resolve_route (the async route walk), ArcSwap-backed registry; transports live in wayhouse
    discovery.rs            `BackendSource` seam + `Discovery` last-known-good cache + refresh_loop (Phase 8)
    sources.rs              `SourceManager` — runtime `backend_sources:` reconcile on reload (discovery analogue of ListenerManager)
    route_hint.rs           push-resolver src_ip→pool table (POST /route-hint), lock-free read
    health.rs               active health-check sweep task (tcp_connect + udp_probe + none; background probes capped at 256, local socket errors are "unknown"); phase 13: publishes each result into the gossip fabric and refreshes each backend's domain_down from it
    gossip.rs               Tier-2 regional health fabric (phase 13, docs/10 "Tier 2"): embedded `foca` SWIM mesh + HMAC-authenticated UDP transport + a per-backend LWW health broadcast, spawned only when `settings.gossip` is set; behind the `gossip` cargo feature (default on), `gossip_disabled.rs` stands in without it
    ratelimit.rs            per-listener token-bucket rate limiter (src_ip + /24 / /64)
    src_conns.rs            per-listener concurrent per-source connection / session cap
    limits.rs               process-wide caps (max_connections / max_udp_sessions / new-session rate)
    geo.rs                  optional MaxMind GeoIP country lookup (GeoDb) for the geo filter
    error.rs                typed errors for the public API: `ProxyError`, `ListenerError`, `SourceError` (no `anyhow` in `wayhouse-core`)
    drain.rs                `ConnTracker`/`ConnGuard` — live connection/session count + registry for graceful shutdown and GET /sessions
    overlay.rs              `BackendOverlay` — runtime POST/DELETE backend edits, layered on the file config
    runtime.rs              owns listener + health + source-manager tasks + route-hint table, holds the ArcSwap
    net.rs                  socket helpers (SO_REUSEPORT bind, IP_PKTINFO, IP_FREEBIND, IP_TRANSPARENT / TPROXY)
    metrics_defs.rs         canonical metric names — ALL metric names live here
    util.rs                 tiny helpers (monotonic now_ms)
  wayhouse/                       binary
    main.rs                 CLI, tracing, runtime bring-up, shutdown
    admin.rs                axum admin API: GET /healthz /readyz /metrics /pools /config /sessions, POST /route-hint /admin/drain /admin/undrain, PATCH+POST+DELETE backend routes, GET/POST/DELETE /admin/sniffers and POST /admin/sniffers/{name}/rollback (listing reports `has_previous`, `fallback`)
    resolver.rs             HttpResolver (reqwest) + GrpcResolver (tonic) + build_resolvers(&Config)
    discovery.rs            ConsulSource / KubernetesSource adapters (Phase 8) + TunnelSource (phase 14 slice 5, `docs/11`) — resolves a pool's backends from wayhouse-controller's backend-peers registry, pinned to a configured pubkey
    dns_srv.rs              DnsSrvSource (Phase 8) — behind the `dns-srv` feature (`hickory-resolver`), `dns_srv_disabled.rs` stands in without it
    grpc_resolver.rs        GrpcResolver (tonic) — behind the `grpc-resolver` feature (`tonic`/`prost`, and `protoc` in `build.rs`), `grpc_resolver_disabled.rs` stands in without it
    sniffer_loader.rs       WasmSniffer + SnifferLoader — the wasmtime-based sniffer loader (Phase 9); behind the `wasm-sniffers` feature, `sniffer_loader_disabled.rs` stands in without it
    procinfo.rs             wayhouse_fd_open / wayhouse_fd_limit — fd sampling (wayhouse_build_info lives in wayhouse_http::metrics)
    reload.rs               SIGHUP + file-watch + admin-triggered reload → rebuild snapshot → atomic swap
    controller_client.rs    `--controller <url>` config source (phase 10+11): initial GET /config + a GET /config/subscribe (SSE) client, reconnect w/ backoff, feeds reload::apply_config
    tunnel_boot.rs          `--tunnel-*` bring-up: `config` (flag validation), `start`/`Running::stop`, `registry` for the `tunnel` source — behind the `tunnel` feature (with `tunnel_client`/`tunnel_address`/`proxy_register`/`live_interface`/`netlink_addr` and `tunnel_source.rs`, the `tunnel` backend source); `tunnel_boot_disabled.rs`/`tunnel_source_disabled.rs` stand in without it and refuse the flags/source
    tunnel_client.rs        `--tunnel-*` (phase 14 slice 4, `docs/11`): brings up this proxy's shared WireGuard interface and subscribes to `wayhouse-controller`'s backend-peers registry, reconciling every registered origin onto the interface's peer list
    tunnel_address.rs       `--tunnel-*` address resolution: registers for an address before the interface comes up, falls back to the saved `<key-file>.address`
    proxy_register.rs       `--tunnel-*` (phase 14 slice 7, `docs/11`): registers this proxy's own pubkey + public endpoint with `wayhouse-controller`'s proxy-peers registry, so every origin's `wayhouse-agent` can peer with it without origin-side reconfiguration
    live_interface.rs       the running WireGuard interface; `readdress` deletes the old tunnel address and assigns a new controller-assigned one, keeping key, port and peers (`docs/11` "Address changes"), via `netlink_addr.rs` (the delete the library lacks). Mirrored in `wayhouse-agent`
  wayhouse-controller/            binary — Tier-1 config distribution (phases 10–14, docs/10 "The controller" + docs/11: `standalone`/`slave` roles, Raft HA, canary rollout, backend/proxy-peers registries)
    store.rs                `Store` — embedded KV (ADR 20, redb since ADR 32; `kv.rs` is the sled-shaped wrapper): revisions + current-pointer trees, catch-up range scan
    kv.rs                   the redb-backed `Db`/`Tree`/transaction surface every store sits on; refuses a `sled` directory (`Error::LegacySled`, no migration, see `docs/migrating.md`)
    init.rs                 `wayhouse-controller init --target systemd|compose|k8s-secret` (dispatched from `main` before any flag parsing): random tokens, UI password, a private CA and the controller/aggregator leaf certificates; refuses to overwrite, files 0600, prints no secret (`deploy/solo/init.sh` is a wrapper). A new secret the bundles need goes here, in the three targets and in the tests
    acme/                   controller-managed ACME (`--acme`, `acme` cargo feature): `store.rs` (sites, sealed account and certificate keys, replicated), `runner.rs` (leader-side issuance and renewal), `dns_plugin.rs` (the `on_acme_dns` solver), `challenge.rs` (HTTP-01), `bundles.rs` (`GET /acme/bundles` for `wayhouse-certsync`, per-source rate limit), `api.rs` (`/acme/*`, `/admin/acme/rewrap`)
    relay.rs                the upward relays' shared part: `RelayError`, `propose` (a `RelayConfig`/`RelayIntent` Raft entry), `wait_until_leader`; the relay cursor itself is `store::RelayCursor`, beside each log
    api.rs                  POST/GET /config, GET /config/subscribe (SSE), GET /config/revisions(+/{rev}(/diff)), POST /config/rollback/{rev}
    peers.rs                 backend-peers registry (phase 14 slice 2, `docs/11`): POST/GET /peers(+/{name}), GET /peers/subscribe (SSE) — origins register here, proxies subscribe
    addresses.rs            tunnel address book: allocation, pinning, release; shared by both peer registries
    lease.rs                `--tunnel-lease-ttl` sweeper: expires owners unseen for the TTL through each registry's `expire` (a replicated `Expire` entry under HA)
    addresses/api.rs        `GET /tunnel/addresses` and the release plumbing over the address book
    proxy_peers.rs           proxy-peers registry (phase 14 slice 7, `docs/11`) — the mirror image of `peers.rs`: proxies register here, origins' `wayhouse-agent`s subscribe
    registry.rs             the registry core both `peers.rs` and `proxy_peers.rs` run on: `Registration` trait, `RegistryState` (log + `current` tree in one transaction, Raft-index-idempotent `register_applied`/`remove_applied`), handlers, subscribe/catch-up
    registry/ha.rs          the registries' write path under HA: the unchanged check (`normalize`/`is_unchanged`, background `Touch`), `Register*`/`Release` through `ha::client::propose_write`, the network-mismatch and not-initialized `503`s
    ha/cluster_state.rs     the cluster's recorded tunnel network + `initialized` marker (replicated; registry entries apply against it, never a node's flag)
    ha/apply_registry.rs    applying `Register*`/`Release`/`Touch` entries into the registries and the address book, crash-idempotent per database
    ha/init.rs              leader-side initialization: asks every voter what pre-HA data it holds (`choose_source`), proposes `SetTunnelNetwork` or `Import`; `--ha-import-source`
    ha/state_machine.rs     also applies the replicated plugin entries (`PluginInstall`/`PluginSetEnabled`/`PluginDelete`/`PluginState`, the last compare-and-set on state revision and entry term) into `plugins::PluginStore`; snapshots carry installs, state and sealed secrets, not module blobs (`plugins/peer.rs` replicates those)
    ha/import.rs            pre-HA data on upgrade: set-aside (`*.pre-ha`), `ImportContent`, `GET /raft/pre-ha`, the once-only `Import` apply
    ha/members.rs           `/admin/ha/members` (list, add, remove, re-address) with the `/raft/whoami` identity check; `--ha-join` nodes are added here
  wayhouse-aggregator/            binary — fleet read/operational-verb path (phase 10+11, docs/10 "The aggregator"); no wayhouse-core/wayhouse-config dependency, stays decoupled from the data-plane crates
    ingest.rs               `IngestStore` — in-memory, latest-write-wins per-instance map (deliberately unpersisted); `IngestPayload` (pool/backend summary + session counts, self-reported `admin_url`)
    api.rs                  POST /ingest, GET /fleet/pools|sessions|healthz|subscribe (SSE)
    fanout.rs               intent-verb fan-out to instance admin APIs — targeted (drain/undrain) + broadcast (backend add/patch/delete, route-hint)
    target.rs               `Target` — the forwarded path as validated segments, pushed onto the instance URL with `path_segments_mut` (never `format!` a decoded path param into a URL)
    trust.rs                `AdminUrlPolicy` — which self-reported `admin_url`s ingest accepts (pusher's own IP, or `--instance-url-allow`); `--ingest-token` (POST /ingest only) vs `--auth-token` (/fleet/*) live in api.rs
  wayhouse-registry/              sniffer registry formats and checks (index, manifest, version selection, verification, `wayhouse-registry-gen`); pure functions, no network; the client lives in wayhouse-ui (docs/sniffers.md)
  wayhouse-ui/                    binary — the admin GUI's BFF (phase 10+11, docs/10 "The admin GUI"); dedicated process, not hosted in the controller or aggregator; holds neither's authority, no wayhouse-core/wayhouse-config dependency
    session.rs              `SessionStore` — in-memory random session ids (ephemeral, like the aggregator's store)
    api.rs                  POST /ui/login|logout, GET /ui/session; merges aggregator_proxy/controller_proxy/ws into the session-gated route group
    auth.rs                 session-cookie gate (`require_session`) — distinct from the controller's/aggregator's bearer-token gates; the browser never holds a bearer token
    aggregator_proxy.rs     proxies fleet reads + phase-9 operational verbs to wayhouse-aggregator (`--aggregator-url`/`--aggregator-token`)
    controller_proxy.rs     proxies wayhouse-controller's config API (submit, revisions, diff, rollback) its `GET /tunnel/addresses`, the registry `DELETE`s that release an address, and the `/plugins` install API (list, upload, install, enable, disable, delete), to wayhouse-controller (`--controller-url`/`--controller-token`)
    proxy_util.rs           shared `forwardable_headers` — both proxies forward the upstream response's headers, not just status+body
    fleet_feed.rs           single shared subscription to the aggregator's `/fleet/subscribe` SSE feed, fanned out via a broadcast channel
    ws.rs                   GET /ws/fleet — the browser's live-updates WebSocket, fed by fleet_feed
    web/                    standalone npm project (own package.json, never a Cargo workspace member) — the React + Vite + TS frontend; `make ui` builds it to `dist/`, served by `--static-dir`
  wayhouse-agent/                 binary — phase 14 (backend transport, `docs/11`) origin-side agent; brings up a local WireGuard interface (`defguard/wireguard-rs`: kernel primary, `boringtun` userspace fallback) and registers its pubkey + fronted backend addresses with `wayhouse-controller`'s backend-peers registry
    keypair.rs              persists this origin's WireGuard private key across restarts — a stable identity, never regenerated
    interface.rs            `bring_up_with` — creates/configures the interface, kernel backend first unless `--userspace` forces boringtun
    address_store.rs        persists the controller-assigned tunnel address next to the key (start-from-saved while the controller is down)
    register.rs             `POST /peers` client — registers once, then re-registers on a fixed interval
    proxy_subscribe.rs      phase 14 slice 7 (`docs/11`): subscribes to `wayhouse-controller`'s proxy-peers registry and reconciles every registered proxy onto this origin's interface — the mirror image of `wayhouse`'s `tunnel_client.rs`
    psk_rotate.rs           polls `GET /peers/{name}/psk` and, for a newer generation, writes the key file, rekeys every peer in place (`LiveInterface::rekey`), records the generation and registers it (the acknowledgement); order: file, device, generation file
    live_interface.rs       the running WireGuard interface; `readdress` deletes the old tunnel address and assigns a new controller-assigned one, keeping key, port and peers (`docs/11` "Address changes"), via `netlink_addr.rs` (the delete the library lacks). Mirrored in `wayhouse`
  wayhouse-web-sync/              binary — renders the `web:` section into Caddy's JSON and loads it over Caddy's admin API (`docs/web-proxy.md`); a separate process, no `wayhouse-core` dependency (only `wayhouse-config`'s serialisable `WebView`)
    render.rs               `render(&RenderInput) -> Value`: the pure renderer, golden-tested; every choice traces to the spike findings (#355)
    sync.rs                 one cycle (`Syncer::run_once`) behind the `Source`/`Loader` traits; the rule: never send Caddy an empty or partial document
    caddy.rs / admin_addr.rs / certs.rs / pools.rs / source.rs   Caddy admin client (unix socket or loopback only), inline PEM, `GET /pools` parser, the wayhouse admin client
  wayhouse-certsync/              binary — keeps `<dir>/<site>/{fullchain.pem,privkey.pem,meta.json}` current from the controller's `GET /acme/bundles` with a gateway token (`docs/acme.md`); HTTP client only, no `wayhouse-core` or controller dependency
  wayhouse-acme/                  ACME client wrapper (`AcmeCa`, behind the `client` feature), the `DnsSolver`/`HttpSolver` traits, the certificate model and renewal arithmetic; no Raft, HTTP server or plugin dependency; a fake CA behind `test-support` is what the controller's tests issue against (`docs/acme.md`)
  wayhouse-http/                  the one place production HTTP clients are built (`builder()`/`client()`, with `--ca-file`'s extra roots, set once from each binary's `main`, and the `X-Wayhouse-Protocol` default header) and, in `protocol` (the protocol version constants, `ProtocolVersion`, and with `server` the `gate` that refuses another major with `426`; the gossip frame has its own `GOSSIP_VERSION` in `wayhouse-core/src/gossip.rs`, independent of `PROTOCOL_MAJOR`), in `sse` (`EventBuffer`, which every `/…/subscribe` client reassembles events with: it keeps only the unterminated tail and refuses one past 16 MiB), and, in `server` (the one constant-time `--auth-token` bearer middleware, `require_bearer`, shared by every fleet HTTP server), in `metrics` (`install()` + the `GET /metrics` route the controller, aggregator and UI mount behind that gate) and `tls` (cargo feature `server`, which every serving binary enables), the native-TLS server side (`TlsListener` for `axum::serve`, hot-reloading `ReloadingCert`, `TlsArgs` + `serve`); test-only CA/cert fixtures in `tests/fixtures/`
  wayhouse-bench/                 latency / load harness vs. NFR N1/N2 (`make bench`)
  wayhouse-fleet-tests/            phase 10+11 slice 12 integration tests — spawns real
                              wayhouse/wayhouse-controller/wayhouse-aggregator/wayhouse-ui binaries as
                              child processes and drives them over real HTTP
                              (`cargo test -p wayhouse-fleet-tests`, included in `make check`); phase 14's
                              `tests/tunnel.rs` is `#[ignore]`d and runs via `make tunnel-e2e`
  wayhouse-sniffer-abi/       wayhouse-sniffer-abi: the guest-side ABI crate the official sniffers (github.com/wayhouse-proxy/sniffers) link; the sniffers themselves are not in this repo
  wayhouse-settings/          wayhouse-settings: `--settings-dir` file layering, flag schema from clap, trial applies with undo (G1); see `docs/12-deployment.md`
  wayhouse-enroll/            wayhouse-enroll: one-time-code enrollment shared by the controller and the node binaries: the code format (`<id>.<secret>`, hash-only at rest), wire types, `psk_secret_name`, the role table (`Role::grant_files`: which files a role receives), the file layout (0700 dir, 0600 files), code input, the pin-checked redeem client, and `cli`/`install` (the `enroll` and `install --systemd` subcommands every node binary routes to before parsing its own flags); the controller side is `wayhouse-controller/src/enroll.rs` (plus `origin.rs`: per-origin tokens as `Kind::OriginToken` hashes, `GET /peers/{name}/psk`, `POST /peers/{name}/psk/rotate`, the `POST /peers` guard) (`POST /enroll` is unauthenticated; codes are `Kind::Enrollment` records in the UI store and `UiOp::Redeem` spends a use atomically)
  wayhouse-secrets/           wayhouse-secrets: the keyring file and XChaCha20-Poly1305 seal/open for secrets at rest (plugin slots and cluster secrets); see `k1` notes in `docs/05-configuration.md` once K1b lands
  wayhouse-plugin-abi/        wayhouse-plugin-abi: the guest-side ABI crate plugins link (version section, `alloc`); see `docs/plugins.md`
  wayhouse-plugin-host/       wayhouse-plugin-host: loads and runs WASM plugins (module/capability inspection, `PluginHost`, `Plugin::init`/`on_timer`, `log`/`state` imports, `bounds`, `CompilePool`, the `wayhouse-plugin-check` conformance binary). The controller serves install records over `/plugins` (opt-in `--plugins`, standalone or HA, `crates/wayhouse-controller/src/plugins*`); the `plugins/peer.rs` moves module blobs between HA replicas (quorum push, catch-up fetch, the rolling-upgrade gate), the `plugins/secrets.rs` keyring seals plugin secrets (XChaCha20-Poly1305; only ciphertext is stored, logged and replicated), the `plugins/net.rs` reqwest transport backs the `http` capability (`wayhouse-plugin-host` `http.rs`/`secret.rs`: policy engine, `${secret:NAME}` expansion, scrubber), the `plugins/hooks.rs` serves the optional webhook listener (token auth, limits, leader forwarding) and `/raft/plugin-hook`, the `plugins/events.rs` feeds `config_revision`/`plugin_changed` events to `on_event` plugins, the `plugins/routes.rs` materialises plugin route sets into the overlay proxies follow (`wayhouse-config` `plugin_routes.rs` merges it into listeners that opted in; `wayhouse` `plugin_overlay.rs` subscribes), the `plugins/runner.rs` tick runner calls enabled plugins that declared `on_timer` (on the Raft leader only under HA) and commits their state with a revision check, as a term-tagged Raft entry under HA
```

Dependency direction: `wayhouse` → `wayhouse-core` → `wayhouse-config` (`wayhouse-bench` → `wayhouse-core`
too, tools only). Never reverse it.

---

## Commands

The toolchain is installed via `rustup`. If `cargo` is not on `PATH`:

```sh
export PATH="$HOME/.cargo/bin:$PATH"     # or: source "$HOME/.cargo/env"
```

`protoc` must be on `PATH` — `crates/wayhouse/build.rs` generates the gRPC resolver
client from `crates/wayhouse/proto/resolver.proto`.

| Task | Command |
|------|---------|
| Everything CI runs | `make check` (fmt check + clippy `-D warnings` + tests) |
| Format | `make fmt` (writes) / `cargo fmt --all --check` (verify) |
| Lint | `cargo clippy --all-targets -- -D warnings` |
| Test | `cargo test --all` |
| Minimal edge build | `make test-minimal` (`wayhouse` with `--no-default-features`: clippy + tests; also in `make check` and the `test` CI job). Optional `wayhouse` cargo features, issue #62: `wasm-sniffers` (wasmtime), `grpc-resolver` (tonic/prost, `protoc`), `dns-srv` (hickory), `tunnel` (defguard_wireguard_rs, netlink: `--tunnel-*` and the `tunnel` source), `gossip` (forwards to `wayhouse-core`'s `gossip` feature: foca/postcard/hmac; `make test-minimal` also covers `wayhouse-core --no-default-features`). `deploy/Dockerfile` has a `wayhouse-minimal` target built that way. Build it with `cargo build --release -p wayhouse --no-default-features` |
| Tunnel e2e | `make tunnel-e2e` (rootless; needs `unshare`, `ip`, `nsenter`; `TUNNEL_BACKEND=kernel\|userspace`, default kernel; also the `tunnel` CI job) |
| Deploy images | `make deploy-images` (needs Docker; builds the six `deploy/Dockerfile` targets and runs `--version` on each; `BIN_SOURCE=prebuilt` uses binaries from `deploy/prebuilt/`) |
| Deploy scan | `make deploy-scan` (after `deploy-images`; needs Docker + `trivy`): Trivy over the seven images (OS packages, embedded Rust crates, secrets) and `Cargo.lock` / the UI's `package-lock.json`, HIGH/CRITICAL with a fix; exits 1 on findings, reports in `target/trivy/`. In CI it is the separate, **informational** `trivy` job after `deploy` (non-blocking; scans `deploy`'s images from a `docker save` artifact; run summary + warnings + `trivy-reports` artifact; the official `aquasec/trivy` image pinned by digest, not `trivy-action`). Rust coverage is GHSA only — `cargo audit` (the `audit` CI job, `make audit`) covers RustSec. Accepted findings: `.trivyignore` |
| Deploy smoke | `make deploy-smoke` (needs Docker; compose demo + `deploy/smoke.sh`; also the `deploy` CI job) |
| Tunnel e2e (nextest) | `make tunnel-e2e-ci` (needs `cargo install cargo-nextest --locked`; writes `target/nextest/ci/junit.xml`; what the CI `tunnel` job runs) |
| Audit | `make audit` (needs `cargo install cargo-audit --locked`): `cargo audit` over the root, sniffers and fuzz lockfiles; exits 1 on a vulnerability, JSON in `target/cargo-audit/`. In CI the **informational** `cargo audit` step of the `checks` job (every PR/queue run, plus nightly; run summary + warnings + `cargo-audit` artifact). Accepted advisories go in `.cargo/audit.toml`, each with a reason and a way out |
| Web proxy e2e | `CADDY_BIN=<caddy> cargo test -p wayhouse-fleet-tests --test web -- --ignored` (real Caddy; CI job `web-e2e` takes the Caddy out of the `wayhouse-caddy` image, in `ci-ok.needs`) |
| Fuzz | `make fuzz` (needs `rustup toolchain install nightly` + `cargo install cargo-fuzz`; see `crates/wayhouse-config/fuzz/README.md`) |
| Bench | `make bench` (latency / load harness vs. NFR N1/N2; see `crates/wayhouse-bench/README.md`) |
| Official sniffers (e2e) | `make sniffers-fetch` (downloads the releases pinned in `.github/pins/sniffers.lock` to `target/sniffers`; needs network), then `cargo test -p wayhouse --release -- --ignored`; CI job `sniffers-e2e` (in `ci-ok.needs`, #296) |
| wayhouse-ui frontend | `make ui` (needs Node/npm; builds `crates/wayhouse-ui/web/` to `dist/`, served by `wayhouse-ui --static-dir`; see `crates/wayhouse-ui/web/README.md`) |
| wayhouse-ui frontend tests | `make ui-test` (vitest) and `make ui-e2e` (Playwright, backend stubbed; both in the `ui` CI job) |
| Markdown | `make docs-fmt` (Prettier, writes) / `make docs-fmt-check` and `make docs-links` (relative links and anchors); both checks are the `docs` CI job. AGENTS.md, HANDOVER.md and `docs/NN-*.md` are in `.prettierignore` for now |
| Website | `site/` (Starlight/Astro, pinned in `site/package-lock.json`) is built by `.github/workflows/pages.yml` into <https://wayhouse-proxy.dev> (deploys on pushes to `main`). The pages are generated from the Markdown in `docs/` by `site/scripts/sync_docs.py` (title from the first `# ` heading, GitHub alerts become asides, relative links are rewritten); sections: `docs/manual/` (everyday use), `docs/deep-dive/` (developer documentation), `docs/reference/`, and the old top-level chapters/guides, which the script places. Never edit `site/src/content/docs/`. Build with `make site`; Starlight fails the build on any broken internal link or anchor |
| Run | `cargo run -p wayhouse -- --config deploy/config.example.yaml` |
| Validate a config | `cargo run -p wayhouse -- --config <file> --check` |
| Reload a running proxy | edit the config file, or `kill -HUP <pid>` |

`WAYHOUSE_LOG` sets the log filter (`WAYHOUSE_LOG=debug`, `WAYHOUSE_LOG=wayhouse_core::health=trace`, …).

---

## Guardrails

### Hard rules — do not break these

1. **Run `make check` before every commit.** CI fails on `cargo fmt` diffs and on any
   clippy warning (`-D warnings`). No exceptions, no `#[allow]` to silence a real lint
   without a one-line justification comment. Run `cargo fmt --all` (the writing form)
   as its own step immediately before that `make check` / commit — a fmt pass from
   earlier in the session does not cover edits made after it, and `--check` only
   reports diffs, it never fixes them. Skipping it has let a `cargo fmt --all --check` failure reach CI.
   The curated clippy lints live in the root `[workspace.lints.clippy]`; a new crate
   opts in with `[lints] workspace = true`.
2. **Keep `unsafe` out of the host crates.** `socket2`/`nix` give safe wrappers for the
   syscalls we need. The only `unsafe` today is the guest-side raw-pointer glue in
   `wayhouse-sniffer-abi` and `wayhouse-plugin-abi` and a counting allocator in a
   `wayhouse-core` test. New `unsafe` needs a `// SAFETY:` comment *and* a note in
   `HANDOVER.md`'s invariants.
3. **The `Snapshot` is immutable after `Snapshot::build`.** Never mutate it in place.
   A config/backend change = build a new `Snapshot` and `ArcSwap::store` it. Only
   `reload.rs` writes the swap; everything else reads.
4. **Nothing on the hot path may block or lock.** Hot path = per-connection accept,
   per-connection pump, and (phase 2) per-datagram handling. No blocking syscalls, no
   `std::sync::Mutex` held across `.await`, no per-iteration heap allocation in the
   copy loop. `Backend::observe` takes a short `Mutex` — that is deliberate and only
   runs on connect success/failure, not per byte. Keep it that way.
5. **Control plane may block; keep it off the data plane's threads conceptually.**
   Health checks, reload, discovery, admin API — these can do slow things. They must
   never stall accept/pump.
6. **All metric names go in `crates/wayhouse-core/src/metrics_defs.rs`** as `pub const`,
   and get documented in [`docs/06-operations-observability.md`](docs/06-operations-observability.md).
   Never inline a metric-name string literal at a call site.
7. **Crate boundaries:** `wayhouse-config` depends only on `serde` + `serde_norway` +
   `thiserror` + `base64` (WireGuard key validation) + `sha2` (plugin route pool names).
   `wayhouse-core` has no HTTP / CLI / `axum` / `reqwest` dependency — that belongs to
   `wayhouse`. External resolvers follow the same seam as sniffers: the `Resolver`
   trait lives in `wayhouse-core`, the HTTP/gRPC clients in `wayhouse`.
   **Poisoned locks:** recover with `lock().unwrap_or_else(PoisonError::into_inner)`
   (same for `read`/`write`) — never `.unwrap()` / `.expect("…poisoned")`. The
   guarded state here is plain data, so one panicked task must not cascade into
   every later caller.
8. **Work on a branch, never directly on `main`.** `main` takes changes only through a
   pull request and the merge queue (required check: `ci-ok`; see `.github/CONTRIBUTING.md`).
   Commit a finished slice, a spec or plan, or a green docs sweep whenever it is useful,
   after `make check` (rule 1). End commit messages with a `Co-Authored-By:` trailer
   identifying the agent that made the change, plus a session/trace trailer (e.g.
   `Agent-Session:`) when the tool provides one. You may push your own working branch
   and open a pull request without asking. **Pushing to `main` or someone else's
   branch, force-pushing over others' work, tags, releases and merging stay the
   user's call.**

### Soft rules — the intended way to work

- **Latency first.** Every design choice is weighed against added RTT (see NFR N1/N2
  in [`docs/01-requirements.md`](docs/01-requirements.md)). If you spawn a task or add
  a hop per connection, say so in the PR/commit and in `docs/latency-ledger.md`.
- **Agnostic core.** Game-specific knowledge only ever lives in optional
  sniffers or in an external resolver — never in `wayhouse-core`'s routing/forwarding paths.
- **Incremental, vertical slices.** Follow the phase plan in
  [`docs/08-roadmap.md`](docs/08-roadmap.md). Don't half-land a phase (e.g. don't add
  a UDP listener type without the session table). Update the roadmap's status legend
  when a phase item lands.
- **Tests with every behavioural change.** Unit tests in the module; end-to-end
  forwarding behaviour in `crates/wayhouse-core/tests/`. Integration tests may use
  `127.0.0.1:0` ephemeral sockets; no other network access.
- **Pre-1.0: prefer clean breaks over compatibility shims.** When you change the
  config schema, touch everything in the "Config schema" and "Config field" rows of the
  table below.
- **Larger work.** Write the design down first (an issue or the PR description) and put what
  stays true into the matching chapter under `docs/`. Implement test-first (show the failing
  run, then the passing one) and verify before claiming done. `.superpowers/` is git-ignored
  scratch. Older dated specs and plans (formerly `docs/superpowers/`) were removed; recover
  one with `git show bb7822170:docs/superpowers/specs/<file>`. Review findings that are deferred go into a GitHub issue, never silently dropped.
- **CI runs are slow** (the repo is public, so hosted minutes are free, but a full run
  takes ~10 min warm and ~22 min cold). Batch pushes, remember that docs-only pushes
  skip CI (`paths-ignore`; a PR always starts the workflow and `ci-ok` still reports,
  with the heavy jobs skipped), put `[skip ci]` in the tip commit message when a code push
  needs no run, and update `ROOTS` in `.github/scripts/changes.py` when adding a job.
  Rule 8 says what you may push without asking.
- Keep comments at the density of the surrounding code. Module-level `//!` docs should
  say what the module is for and note deliberate simplifications.

### When you touch X, also touch Y

| Change | Also update |
|--------|-------------|
| Config schema | `wayhouse-config` raw+resolved types, `validate()`, `config.example.yaml`, `docs/05`, and regenerate `crates/wayhouse-config/schema/config.schema.json` (`docs/05` "Editing through the controller API" has the command; a test fails when it is stale) |
| A new controller call from `wayhouse` or `wayhouse-agent` | the `PROXY`/`AGENT` lists in `wayhouse-controller/src/scoped_auth.rs` (a call left off gets a 401 and fails quietly, e.g. live feature overrides), its tests, and the route lists in `docs/12-deployment.md` |
| A new route an enrolled origin's agent calls | the `ORIGIN` list (and `AGENT` if the shared token may too) in `scoped_auth.rs`; the handler reads `Extension<Caller>` and holds `Caller::Origin(n)` to `n` (`origin.rs`: `guard` for `POST /peers`, the psk routes). A tunnel key generation is its own sealed secret (`wayhouse_enroll::psk_secret_name_gen`), never edited in place |
| A new unauthenticated controller route, or a new kind of enrollment role | `wayhouse-controller/src/enroll.rs` (body limit, per-address and per-id limit, one answer for every refusal, no secret in logs: `tests/enroll_log.rs`), the role's grants in the redeem response, and `docs/12-deployment.md` "Enrolling an origin agent". A role that receives the keyring or the admin token must set `needs_step_up` (and the golden unit test in `install.rs` covers a new unit shape). The controller role adds `POST /enroll/ha-join` (same guards) and the joining side in `ha/join.rs`; a change to either needs `fleet-tests/tests/ha_join.rs` |
| New metric | `metrics_defs.rs`, `docs/06` |
| Wire format of a component protocol (HTTP/JSON, SSE, raft RPC, gossip frame) | breaking change: bump `PROTOCOL_MAJOR` (additive: `PROTOCOL_MINOR`) in `wayhouse-http/src/protocol.rs`; a breaking *gossip frame* change bumps `GOSSIP_VERSION` in `wayhouse-core/src/gossip.rs` instead (not `PROTOCOL_MAJOR`: gossip is UDP and has no N / N-1 window); a new component-facing route goes behind `wayhouse_http::protocol::gate`; `docs/10` "Versioning"; add or update the newest row of the version table in `docs/upgrading.md` (checked by `.github/scripts/check_upgrading_doc.py`); the N / N-1 window is described in `docs/10` "Versioning" and `docs/upgrading.md` |
| Config field (even optional) | bump `CONFIG_SCHEMA_VERSION` and add the dotted path to `FIELD_SINCE` in `wayhouse-config/src/version.rs` (`docs/05` "Schema version") |
| Controller store layout | bump `STORE_FORMAT` in `wayhouse-controller/src/store.rs`, migrate older formats in `Store::open`, and add the row to `docs/upgrading.md`; a change that cannot be migrated (the 0.3.0 `sled` to `redb` switch) also needs a section in `docs/migrating.md` |
| New admin UI route (BFF) | the handler in `wayhouse-ui/src/controller_proxy.rs` (viewer or admin router), the operator-forbidden list in `wayhouse-ui/src/api.rs` if it is admin-only, the typed client in `web/src/api.ts` and `types.ts`, and the demo mock (`web/src/demo/mock.ts`) |
| UI page or component | a vitest next to it (`make ui-test`), a Playwright journey when it adds a flow (`make ui-e2e`), the rules in `docs/design-system/` (tokens, accessibility), `aria-disabled` not `disabled` on `Button`; `make ui` must build |
| Compose or systemd bundle (`deploy/`) | `deploy/lint.sh` (pins the flags and mounts), `deploy/solo-smoke.sh` / `smoke.sh`, `deploy/README.md`, `docs/12-deployment.md`, and `wayhouse-controller/src/init.rs` when the bundle reads a new secret or file (the solo bundle is https from the `init` certificates and sets no `--allow-insecure-*` flag) |
| A controller or aggregator client call that carries a token | `wayhouse_http::bearer::check_bearer_transport` at start (or `check_bearer_transport_global` where there is no `Args`), so plain `http://` beyond loopback is refused unless `--allow-insecure-controller`; `crates/wayhouse-fleet-tests/tests/plain_http_token.rs` lists the binaries |
| New page under `docs/` | nothing to register: `site/scripts/sync_docs.py` picks up every `docs/**/*.md` (new section pages go under `docs/manual/` or `docs/deep-dive/`); run `make site` to confirm it builds with valid links |
| New routing matcher / balancer | `docs/03`, `config.example.yaml`, tests |
| Registry index / manifest format or the sniffer ABI version rules | `wayhouse-registry` (`index.rs`, `plugin_index.rs`, `catalog.rs`, `compat.rs`), `wayhouse-ui` (`registry_client.rs`, `registry_api.rs`, `plugin_registry_api.rs`) and the web registry views, the golden `tests/golden/index.json`, `docs/sniffers.md`, the registry spec |
| New / changed sniffer seam | `wayhouse_core::sniff`, `docs/03`, `docs/08` (Phase 9). NB: no game sniffers are compiled in — they load as sniffers (Phase 9), never as core code or a fork. |
| Sniffer ABI (wire format or `wayhouse.abi` version) | `crates/wayhouse-sniffer-abi`, `HOST_ABI` in `sniffer_loader.rs`, the rev pinned in the sniffers repo's `Cargo.toml`, rebuilt sniffer releases, then `.github/pins/sniffers.lock` (`docs/sniffers.md`) |
| Plugin ABI (imports, exports, capability format or `wayhouse.plugin-abi` version) | `crates/wayhouse-plugin-abi` constants, `HOST_ABI` in `wayhouse-plugin-host`, `docs/plugins.md` |
| New optional `wayhouse` cargo feature | `crates/wayhouse/Cargo.toml` `[features]` (on by default), a `*_disabled.rs` stub that fails startup with a message naming the feature when the config needs it, a `--no-default-features` test, the AGENTS.md command table |
| Finished a roadmap item | status legend in `docs/08-roadmap.md`, `README.md` status block |
| New per-connection task or hop | `docs/latency-ledger.md` |
| Architectural decision | ADR table in `docs/09-technology-choices.md` |
| Release or version change | `.github/RELEASING.md`, `.github/workflows/release.yml` and `tag-release.yml` (the tag-by-workflow path), `.github/CONTRIBUTING.md` (conventions), `deploy/README.md`, `.github/scripts/check_version_policy.py` (never reach 1.0 by tooling) |

---

## Architecture invariants

- **Data plane / control plane split.** Data plane reads an immutable `Snapshot` via
  `ArcSwap::load`; control plane builds new snapshots. No shared mutable config.
- **One accept task per (listener × worker)**, each with its own `SO_REUSEPORT`
  socket. Sessions are pinned to their accepting worker (matters for phase 2's
  thread-local UDP session table).
- **`BackendGuard` = one reserved session slot.** Held for the whole connection,
  released on `Drop`. It also carries passive health signals (`guard.observe(ok)`).
- **Health is advisory and eventually-consistent.** `healthy` is an `AtomicBool`;
  reads are lock-free. `rise`/`fall` thresholds live on the `Backend`.
- **Reload carries backend health across the swap by address.** New backends start
  optimistically healthy; the checker corrects within one interval.
- **The controller store (redb, `kv.rs`) has one writer.** Never write to a database from
  inside a `transaction` closure (it deadlocks without an error), and never hold an `Iter`
  across an `.await` (it pins a read transaction and stops page reclamation).
- **No cross-instance shared state** (v1). Proxy instances are independent; HA is an
  anycast/L4-LB concern in front.

---

## Roadmap position

**All roadmap phases 0–14 are built**: the data plane (0–9, plus a
data-plane-completion pass and a perf pass — `splice(2)` TCP pump, `recvmmsg`
UDP ingress, timing-wheel idle expiry), the distributed control plane (10–13:
fleet aggregation, global config/intent store with hierarchy / HA / canary /
RBAC, regional health gossip — [`docs/10`](docs/10-distributed-control-plane.md))
and the WireGuard backend transport (14 — [`docs/11`](docs/11-backend-transport.md)).
No slice is in flight; remaining work is the open GitHub issues.

For current state and traps, see [`HANDOVER.md`](HANDOVER.md) (capped at 16 KB by CI);
for per-feature latency cost, [`docs/latency-ledger.md`](docs/latency-ledger.md); for what is
built and what is ahead, [`docs/08-roadmap.md`](docs/08-roadmap.md); for locked architectural decisions,
the ADR table in [`docs/09-technology-choices.md`](docs/09-technology-choices.md).
