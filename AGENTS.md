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

A Cargo workspace under `crates/` (binaries and libraries), `docs/` (design, source of
truth), `deploy/` (Dockerfile, compose, k8s, `config.example.yaml`). Read each crate's
`//!` docs and `Cargo.toml` for what it holds.

Dependency direction: `wayhouse` → `wayhouse-core` → `wayhouse-config` (`wayhouse-bench` → `wayhouse-core`
too, tools only). Never reverse it.

Rules the code layout does not show on its own:

- **Stay decoupled:** `wayhouse-aggregator` and `wayhouse-ui` take no `wayhouse-core` or
  `wayhouse-config` dependency; `wayhouse-web-sync` uses only `wayhouse-config` (`WebView`);
  `wayhouse-certsync` takes neither `wayhouse-core` nor the controller; `wayhouse-acme` has
  no Raft, HTTP server or plugin dependency; `wayhouse-registry` is pure (no network).
  `wayhouse-ui/web` is a standalone npm project, never a workspace member.
- **HTTP:** production clients are built only through `wayhouse-http`. Never `format!` a
  decoded path parameter into a URL (`wayhouse-aggregator/src/target.rs`). The browser never
  holds a bearer token, and the UI holds no authority of its own over the fleet.
- **Secrets:** enrollment codes are stored as hashes only; plugin secrets are stored, logged
  and replicated only as ciphertext. A new secret the deploy bundles need goes into
  `wayhouse-controller init`, all three of its targets, and its tests.
- **Tunnel:** an origin's WireGuard key is never regenerated. A tunnel key rotation is
  ordered key file, device, generation file. `live_interface.rs` is mirrored in `wayhouse`
  and `wayhouse-agent`: change both.
- **HA:** replicated registry entries apply against the recorded cluster state, never a
  node's own flags, and applying them must be crash-idempotent.
- **Web proxy:** never send Caddy an empty or partial document; its admin API is reached
  over a unix socket or loopback only.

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
| Audit | `make audit` (needs `cargo install cargo-audit --locked`): `cargo audit --deny warnings` over the root and fuzz lockfiles; exits 1 on a vulnerability or an unmaintained, unsound or yanked crate, JSON in `target/cargo-audit/`. In CI the **blocking** `cargo audit` step of the `checks` job (every PR/queue run that changes code, plus nightly; run summary + errors + `cargo-audit` artifact). Fix a finding with a lockfile bump; accept one only in `.cargo/audit.toml`, with a reason and a way out (a yanked crate has no ID to accept, so it must be bumped) |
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
