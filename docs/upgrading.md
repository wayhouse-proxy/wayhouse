# Upgrading a fleet

How to move a running deployment to a newer version one component at a time, without a
flag day. This page is the operator's view of what is built. Releases and tags are in
[`RELEASING.md`](../.github/RELEASING.md).

## Compatibility rules

- **Window: N and N-1.** Two adjacent minor versions of the product (0.N and 0.(N-1)) are
  meant to run side by side during an upgrade. While the product is 0.x, "minor" is the
  second number.
- **Protocol major** must match. A node that receives another major (or an unreadable
  `X-Wayhouse-Protocol` header) answers `426` and counts it in
  `wayhouse_protocol_mismatch_total`. A breaking wire change bumps the major and, to keep
  the window honest, must ship with a gate that also admits the previous major for one
  product minor and routes those requests to a compatibility shim; every other major
  still gets `426`. Today the gate admits only the current major and no shim exists,
  because no second major exists yet.
- **Protocol minors are additive.** A sender only uses a newer optional field or route
  with a peer that has said it understands it: every request carries the caller's
  version and every response the server's, and a peer whose version is not known yet
  gets the baseline. Receivers ignore unknown JSON fields.
- **Config** is the exception to "controllers first": the config `schema_version` is the
  minimum schema a document needs, and the controller refuses (`422`) a document newer
  than the lowest `max_config_schema` any live proxy registration reported. Upgrade
  every proxy **before** you use a config field the new version introduced.
- **Store**: a controller refuses to open a store written by a newer build and migrates
  an older one once, on open. The one exception is the 0.3.0 engine change from `sled` to
  `redb`: the format marker did not move, a 0.3.0 controller refuses a `sled` directory
  outright and nothing is migrated (see
  [Migrating from 0.2.0 to 0.3.0](migrating.md#from-020-to-030)).

What is and is not checked: the header check enforces protocol **majors only**. The
N / N-1 product window itself is a rule kept by review (see the `AGENTS.md` row for wire
changes) and exercised by tests that inject an older protocol minor into a real fleet
(`crates/wayhouse-fleet-tests/tests/mixed_versions.rs`). Once two releases exist, the
non-required `compat` workflow also runs the previous release's images against the
current ones.

## Version table

One row per release, newest first. A CI check
(`.github/scripts/check_upgrading_doc.py`) fails when the first row disagrees with the
constants in the source, so a protocol, schema, store or ABI change cannot land without
its row. Use `unreleased` for the product column until the release is tagged.

| Release | Protocol | Config schema | Store format | Sniffer ABI |
| ------- | -------- | ------------- | ------------ | ----------- |
| 0.6.0   | 1.3      | 4             | 2            | 0.1         |
| 0.5.0   | 1.3      | 4             | 2            | 0.1         |
| 0.4.0   | 1.3      | 4             | 2            | 0.1         |
| 0.3.0   | 1.2      | 3             | 1            | 0.1         |
| 0.2.0   | 1.1      | 2             | 1            | 0.1         |
| 0.1.0   | 1.0      | 1             | 1            | 0.1         |

## Upgrading from 0.5.0 to 0.6.0

No wire, schema or store format changes. The plugin ABI is 0.4, so plugins need new builds, and shared SSO sessions need every controller upgraded first: see [From 0.5.0 to 0.6.0](migrating.md#from-050-to-060).

## Upgrading from 0.4.0 to 0.5.0

The checklist for this release, with every breaking change (TLS 1.3 only and the hybrid key exchange, `--allow-insecure-ha`, the step-up key, signatures, tunnel keys), is [From 0.4.0 to 0.5.0](migrating.md#from-040-to-050). Two of the changes are detailed here.

**`init` makes an ML-DSA-65 private CA.** The CA and the certificates `wayhouse-controller init`
writes are now signed with ML-DSA-65 (FIPS 204) instead of ECDSA P-256, so a quantum computer
cannot forge them. An existing `tls/` directory keeps working, `cert` renews its certificates
with the algorithm of its CA, and nothing needs to change until you want the new algorithm: run
`init` into a fresh directory, point every component's `--ca-file` at the new `ca.pem`, and give
enrolling agents the new `--pin`. A client that cannot verify ML-DSA certificates yet takes
`init --key-algorithm p384`; `init --target k8s-secret` defaults to P-384 because the kubelet's probes are Go clients. Details: [Certificate algorithm](12-deployment.md).

**Every tunnel origin needs a preshared key.** Before, an origin that never enrolled ran
without one. Now the agent refuses to start without a key file, the controller answers `422`
to a registration that names no `psk_secret`, and a proxy never configures a peer without its
key. To move a running tunnel setup:

1. Give the controller a `--secret-key-file` (it seals the keys) and every proxy that serves a
   tunnel origin the same file (it opens them). Back the file up: a lost key makes every
   sealed key unreadable. See [secrets](12-deployment.md).
2. Enroll every origin again (`wayhouse-agent enroll`, see
   [Enrolling an origin agent](12-deployment.md)). Enrolling mints the key and writes it to
   `<data-dir>/tunnel-psk`.
3. Restart the agent. Until it registers again with its key, proxies skip the old keyless
   registration, so that origin is unreachable during the switch.

Registrations stored before the upgrade still decode and replay; they are just never applied.
Details and the three places that enforce it: [backend transport](11-backend-transport.md#preshared-key).

## Upgrading from 0.3.0 to 0.4.0

The plugin ABI moves from 0.1 to **0.3** and the plugin support level under HA from 4 to **7**
(manifest and capability bindings, see [`plugins.md`](plugins.md)). The host still requires an
exact ABI match, so every plugin module is rebuilt against `wayhouse-plugin-abi` 0.3 and
uploaded again; a 0.1 module answers `the plugin declares ABI 0.1, this host speaks 0.3`. Under
HA, upgrade every controller before installing a plugin: the leader refuses installs while a
member reports a lower level. The steps are in
[Migrating from 0.3.0 to 0.4.0](migrating.md#from-030-to-040).

Protocol 1.3 adds `region` and `tags` to the proxy's push to the aggregator (`--region`,
`--tag`, see [operations](06-operations-observability.md)). The change is additive: a proxy on
0.3.0 pushes none and lists without a region or tags; upgrade the aggregator first to see them.

Confirm-and-revert for config revisions (a revision on trial, see
[operations](06-operations-observability.md)) follows the same rule under HA: upgrade every
controller first, the leader refuses to start a window while a member reports no support.

Feature-flag overrides: a proxy keeps the last accepted document in
`--feature-overrides-file` and reads it at start. An older controller (404/501 on
`/features/overrides`) clears a proxy's overrides, so upgrade controllers before proxies and do
not mix builds behind one `--controller` URL.

Stored UI data (dashboards, themes, filters, see [ui-data.md](ui-data.md)) follows the same
rule under HA: upgrade every controller before the first save, feature-flag override or operator node tag. Upgrade the aggregator before the UI backend too: a newer UI backend lists nodes without operator tags (reply header `X-Operator-Tags: unavailable`) while the aggregator lacks `POST /fleet/nodes/query`, but a bulk `resolve` would not see them.

The config schema moves to **4**: the `features:` section (feature flags, see
[configuration](05-configuration.md)) needs `schema_version: 4`. Declare it only once every proxy
that will receive the document runs 0.4.0; an older proxy refuses the document.

`settings.admin.auth_token` and `settings.gossip.psk` also accept `{ secret: <name> }` at schema 4
(see [configuration](05-configuration.md)); plaintext values keep working and are warned about.
An older proxy refuses a document that uses a reference, so the same rule applies. One more
change for existing documents: an all-digit or `true`/`false` token or PSK written without quotes
(`auth_token: 1234567890123456`) is now refused with a "must be quoted" error; put quotes around it.

**Plaintext secrets in old revisions** (store format 2). A controller that opens a format 1 store
scrubs `settings.admin.auth_token` and `settings.gossip.psk` out of every config revision that a
newer one has replaced (they read `[redacted]`), out of the entries of its Raft log and its
saved snapshot that carry those revisions, and then keeps doing so as revisions retire. It runs
at every start, so a crash part-way just repeats it. A revision keeps its secret while it is the
live one, the fallback of a trial, or the newest promoted revision of its config schema (an older
proxy still starts on it); `POST /config/rollback/{revision}` to a scrubbed revision answers `409`.
Nothing about the wire changes, so a mixed fleet keeps working, but an older controller keeps its
plaintext history until it is upgraded and can still send it in a log catch-up or snapshot (the
upgraded node scrubs what it applies). Freed database pages, backups and logs outside the process
are out of reach, and a build older than this one refuses a format 2 store. **Rotate any token or
PSK that was ever stored in plaintext in a config.**

The cluster secret store (`PUT /secrets/{name}`, the UI data level is now 4) follows the
same rule: upgrade every controller before the first secret write; the leader answers `409`
while a member runs an older build. A proxy that resolves `{ secret: name }` needs the same key
file as its controller. The plugins file (`--plugins-file`) reconciles on the leader only under HA.

## Upgrading from 0.2.0 to 0.3.0

0.3.0 replaces the controller's embedded database (`sled` to `redb`) **without a
migration**: a 0.3.0 controller refuses a 0.2.0 data directory, so the directory is moved
aside and the config, plugin installs and secrets are restored by hand. Everything else is
additive and opt-in (the `web:` config and Caddy, controller-issued ACME certificates,
plugin port routes). The step-by-step guide, with what is lost and how to get it back, is
[Migrating from 0.2.0 to 0.3.0](migrating.md#from-020-to-030). Version numbers in short:
protocol 1.2, config schema 3 (`web:` needs every proxy on 0.3.0 first), plugin ABI still
0.1, plugin support level 4 under HA.

## Upgrading from 0.1.0 to 0.2.0

0.2.0 is the first release with a real upgrade step. Things to know before you start:

- **Gossip does not cross the version.** 0.2.0 gossip frames carry a magic byte and
  `GOSSIP_VERSION`; a 0.1.0 node and a 0.2.0 node drop each other's datagrams. While a fleet
  runs both, health votes and domain quorum are not shared between old and new nodes, and each
  node falls back to its own checks. Existing player traffic is not affected, but nodes can
  briefly disagree on backend health, so new sessions may be placed differently on old and new
  nodes. This is the one exception
  to the N and N-1 window (see [docs/10](10-distributed-control-plane.md)).
- **Registry names.** A name must be 1 to 64 characters of `A-Za-z0-9._-` and not
  `subscribe`; see "Dedupe first" below for the check to run before the first replica is
  upgraded.
- **Bundled sniffers moved.** The official WASM sniffers now live in
  [`wayhouse-proxy/sniffers`](https://github.com/wayhouse-proxy/sniffers) and are no longer
  built from this repository. Get them from that repository's releases, install them from the
  UI's registry page, or copy them into the directory named by `settings.sniffers.dir`
  (see [sniffers.md](sniffers.md)). `.github/pins/sniffers.lock` in this repository only pins the
  releases the CI loader tests run against; it has no effect on a deployment.
- **Config schema 2.** `listeners.plugin_routes` is a schema 2 field. A 0.1.0 proxy cannot
  parse it, so use it only after every proxy runs 0.2.0. The controller enforces this on
  submit (`422` naming the lowest live proxy maximum). A proxy that does not announce a
  schema (0.1.0) is sent only revisions that need schema 1: one that first starts after the
  first schema 2 revision exists gets the newest schema 1 revision, not the newer ones, and
  keeps it until it is upgraded.
- **Plugin ABI.** The version table has no plugin column: the plugin ABI was 0.1 in 0.2.0 and the host
  requires an exact minor match while the major is 0 (0.3 since 0.4.0, 0.4 since 0.6.0).

## Order of operations

1. **Aggregator and UI** (the read side).
2. **Controller tiers**, leaf `slave` tiers first and the root tier last. A `slave` tier
   is a child controller under a parent. Inside the window either order works because
   of the gating rule above; going leaves-first keeps the root, which owns writes, on the
   version your operators have run longest.
3. **Raft HA inside one tier**, see below. A tier made of several controllers is a
   different mechanism from the parent and child tiers.
4. **Proxies and agents**, a few at a time: drain, upgrade, rejoin.
5. **Config fields** introduced by the new version, only after every proxy runs it.

Check the fleet view in the UI between steps: an instance more than one minor behind the
newest, on another protocol major, or that refused a request for an incompatible protocol
in the last five minutes is red; one minor behind is yellow.

The fleet view lists only the instances that push to the aggregator, which are the
proxies. Controllers, the aggregator, the UI and agents do not appear in it. For those,
read `wayhouse_build_info` on each component's `/metrics` between steps (its `version` and
`protocol` labels).

## Controller tiers

Upgrade a tier completely (all its replicas, see below) before moving to its parent.
Parent-to-child and child-to-parent calls both carry protocol versions, so a child one
minor older than its parent is sent only baseline fields. A `slave` tier relays writes
upward through its leader; a tier mid-upgrade keeps relaying as long as the protocol
major matches.

The only protocol-gated field today is the registration `capabilities` answer, which tiers do
not use, so for the tier path "baseline fields" comes down to the relay working across a minor
difference. That is tested with real binaries: a `slave` tier started one minor behind its
parent relays the parent's config, and after it restarts on the newer build (same data dir) it
resumes from its relay cursor and receives the next revision once. Raft replicas are a
different mechanism and are not covered by that test (see below).

## Raft HA inside a tier

Replicas of one tier replicate through Raft; `/raft/*` carries the same protocol header
check, and changing a raft RPC payload counts as a breaking wire change.

1. Upgrade the **followers** one at a time. Wait for the upgraded node to catch up
   (`GET /admin/ha/members` shows it as a voter again) before touching the next.
2. There is no leader-transfer command. To move leadership, stop the leader process; the
   followers elect a new leader within the election timeout and writes resume through it.
3. Upgrade the former leader last.

**Dedupe first.** Since 0.2.0 a tier's replicated registries refuse a registration whose
WireGuard public key another name already holds (`409`). That check runs when a log entry
is applied, so a 0.2.0 node can reject an entry that a 0.1.0 node accepted, and a fresh
node replaying an old log does the same; the replicas would then hold different registry
contents. Before the first replica is upgraded, list `GET /peers` and `GET /proxy-peers` on
the tier and `DELETE` every extra name that shares a public key with another, keeping the
one that is in use. Also rename every name outside `[A-Za-z0-9._-]`, longer than 64 bytes, or
equal to `subscribe`: since 0.2.0 a new registration with such a name is refused at submit
time (`422`). Entries already in the log are not revalidated when applied, but a node
whose registration refresh is refused under 0.2.0 drops out of the registry.

This sequence is **not covered by an automated test** (the fleet tests do not run a
rolling Raft upgrade); treat the first use in your environment as a rehearsal. A write
that a follower forwards to the leader is sent with the follower's protocol version, not
the original caller's; that is harmless inside the window because receivers ignore
fields they do not know.

## Proxies

A proxy upgrade relies on draining:

1. `POST /admin/drain`: the instance reports not ready, so the load balancer or anycast
   routes new clients elsewhere. The data path keeps running.
2. Wait for sessions to end (`active_conns` in `GET /config`, or let
   `shutdown_grace_sec` expire).
3. Stop the old process, start the new one, check `GET /readyz`, and let the load
   balancer bring it back.

A config reload that replaces a UDP listener no longer drops new flows while the old
group drains (#186), but it ends that listener's live sessions: the old workers close
their sockets at once, and each client opens a fresh session in the replacement group on
its next datagram (possibly from a new upstream source port). Plan a reload that changes
a UDP listener like a short blip for its players. A listener that is removed, or whose
bind address changed, still drains as described above. See
[A config reload that replaces a UDP listener](06-operations-observability.md).

## Agents

Agents register with the controller like proxies do. Upgrade them after the controller
tier they register with; an agent one minor older than its controller works against
baseline fields.

## Kubernetes

The same order applies, with a rolling update (`maxUnavailable: 1`) and the readiness
probe gating each step. Pending [#88](https://github.com/wayhouse-proxy/wayhouse/issues/88):
the packaged manifests for this do not exist yet, so this section describes the intent,
not a tested procedure.

## Rollback

Roll back in the reverse order. A downgrade is safe inside the window for the protocol.
The 0.3.0 controller database is a different engine: go back to 0.2.0 only through the
`sled` data directory you kept when you upgraded
([guide](migrating.md#rollback)).
A controller store that a newer build has migrated cannot be opened by an older build
(`FormatTooNew`): restore the store from a backup taken before the upgrade, or keep the
upgraded controller. Config documents that use a field of the newer schema are rejected
by older nodes, so revert the controller to the previous config revision first.

## Troubleshooting

| You see                                                                                                 | It means                                                               | What to do                                                                                                         |
| ------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------ |
| `426` with `wayhouse protocol <peer> is not compatible with this node (<ours>): upgrade the older side` | The two sides have different protocol majors.                          | Upgrade the older side; a log line with the same text and `wayhouse_protocol_mismatch_total` name the route group. |
| `config schema_version N is newer than this build supports (max M)`                                     | A document needs a newer schema than this node knows.                  | Upgrade the node, or submit a document that declares a lower `schema_version` and does not use the newer fields.   |
| `` `path` needs schema_version N or higher ``                                                           | The document uses a field newer than the `schema_version` it declares. | Set `schema_version: N` once every proxy supports it.                                                              |
| Controller refuses a config with `422` naming a proxy's maximum                                         | A live proxy registration reports a lower `max_config_schema`.         | Upgrade that proxy first.                                                                                          |
| `store <path> has format N, newer than this build supports` (`FormatTooNew`)                            | An older controller was pointed at a store a newer build migrated.     | Run the newer build, or restore the pre-upgrade store backup.                                                      |
