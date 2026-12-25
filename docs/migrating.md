# Migrating

One section per release, newest first. Each is the operator's checklist for moving a running
deployment from the previous release. The general rules for any upgrade (compatibility window,
order of operations, draining a proxy) are in [Upgrading a fleet](upgrading.md); a section here
covers only what is specific to that release. To skip a release, work through the sections in
order.

## From 0.5.0 to 0.6.0

The plugin ABI is now 0.4 (the `fleet_nodes` capability, see [plugins](plugins.md#fleet-nodes-fleet_nodes-abi-04)) and the plugin support level under HA is 8. The host requires an exact `major.minor` match while the major is 0, so every plugin module is rebuilt against `wayhouse-plugin-abi` 0.4 and uploaded and approved again (a 0.3 module answers `the plugin declares ABI 0.3, this host speaks 0.4`). Under HA, upgrade every controller before installing a plugin: the leader refuses installs while a member reports a level below 8. An installed 0.3 plugin, the ACME DNS plugin included, stays listed with the ABI error as `last_error` and does not run until the rebuilt module is installed.

The official plugins for ABI 0.4 are `acme-dns-cloudflare` 0.3.0, `pelican` 0.3.0 and the new `dns-steering` 0.1.0. Install the new version of each plugin you use after the controllers are upgraded.

Under HA, upgrade every controller before you turn on `--session-store controller` for single sign-on: new sessions are refused while a member runs an older build.

Every program now reads its token and password files again while it runs (before: once, at start) and takes over a changed value by itself, with a window in which the old one still works ([how](manual/security/secrets-and-tokens.md#change-a-token-without-a-restart)). A 0.5.0 program does not, so do not change a token until the whole fleet runs 0.6.0. After that, a new value written to a token file goes live without a restart, and every program that shares the token needs it within four minutes.

Proxies now report themselves to the controller every 15 seconds (before: every 60). `--public-addr` is optional and only needed by a plugin that reads `fleet_nodes`.

## From 0.4.0 to 0.5.0

0.5.0 moves every signature and key exchange to post-quantum algorithms. Nothing needs a data migration, but several things stop working until you act. In the order you will meet them:

1. **Check what talks to the fleet over TLS** (below): TLS 1.2-only services, tools without the hybrid key exchange, and plain-http HA peers.
2. **Enroll every tunnel origin again**: a preshared key is mandatory now.
3. **Make a new step-up key**, if you mint enrollment codes from the console.
4. **Know that old signatures are gone**: official sniffers and plugins signed with the old key no longer verify.
5. **Optionally** move the private CA to ML-DSA-65.

Upgrade controllers, aggregator, UI and proxies in the usual order ([Upgrading a fleet](upgrading.md#order-of-operations)). A 0.4.x client offers the hybrid key exchange first, so a rolling 0.4.x to 0.5.0 upgrade of the TLS links works.

### TLS 1.3 only, hybrid key exchange, plain-http HA peers (breaking)

Every TLS listener and client of wayhouse now speaks TLS 1.3 only, so a classical-only key exchange can no longer be negotiated; a client that supports only TLS 1.2 cannot connect any more. The fleet's own links (the controller, aggregator and proxy admin listeners, and every client of wayhouse) accept **only** the post-quantum hybrid key exchange X25519MLKEM768, so a tool without it (curl or a Prometheus built on an old TLS library) cannot reach them: use a current one, or put a terminator in front. The console (`wayhouse-ui`) and the ACME client keep a classical fallback, for browsers and public CAs. Plain-http HA peers (`--ha-peers`, `--ha-advertise`, `--ha-join-via`, `POST /admin/ha/members`) have their own opt-out, `--allow-insecure-ha`; `--allow-insecure-controller` no longer covers them. It only covers `--parent-url` now.

What to check before the upgrade:

- A **TLS 1.2-only** third party that wayhouse calls (a Consul, a resolver, a registry host, a private ACME CA) fails. Put a current terminator in front of it or upgrade it.
- A **client of the fleet's listeners** without X25519MLKEM768 (an old curl, a Prometheus built on an old TLS library, a kubelet before Kubernetes 1.33) cannot connect. Update it, or start the controller, aggregator or proxy admin with `--tls-allow-classical-kx` (or `allow_classical_kx` in a settings file).
- A cluster that **relied on `--allow-insecure-controller` for plain-http HA peers** refuses to start. Use `https://` peer addresses, or pass `--allow-insecure-ha` on a network that is private by construction.

### Step-up key file `v1` is refused (breaking)

The enrollment step-up key is ML-DSA-65 now. A key file written by 0.4.x (`v1`, Ed25519) is refused at start with a clear message. Make a new one with `wayhouse-controller step-up init --generate` ([how](12-deployment.md#enrolling-a-proxy-an-aggregator-or-a-ui)) and give the controller the new public key file (`--enroll-step-up-pubkey-file`). The console asks for the same passphrase as before only if you give `step-up init` the same one; the derived key is a different one either way.

### Ed25519 and minisign signatures are no longer accepted (breaking)

Official sniffers and plugins, and the release feed, are signed with ML-DSA-65 keys pinned in the build. A 0.5.0 install cannot install an official sniffer or plugin version that was signed with the old minisign key (sniffers up to 0.1.2, plugins up to 0.2.0): use the re-published versions (sniffers 0.1.3, plugins 0.2.1) or newer. Other registries are unaffected unless they publish signatures: a signature in the old format is an error, never a quiet downgrade to unsigned. 0.4.x installs cannot verify the new signatures and do not see the new release feed, so they get no update notice: upgrade them by hand.

### Every tunnel origin needs a preshared key (breaking)

The agent refuses to start without a key file and the controller answers `422` to a registration without `psk_secret`. Give the controller and every proxy that serves a tunnel origin the same `--secret-key-file`, then enroll each origin again; the full steps are in [Upgrading a fleet](upgrading.md#upgrading-from-040-to-050). Until an origin enrolls again, proxies skip its old registration and it is unreachable.

### The private CA (optional)

`wayhouse-controller init` now makes an ML-DSA-65 CA and certificates. An existing `tls/` directory keeps working and `cert` renews with the CA's own algorithm. To switch, run `init` into a fresh directory, point every `--ca-file` at the new `ca.pem` and give enrolling agents the new `--pin`. A client that cannot verify ML-DSA certificates takes `init --key-algorithm p384`; `init --target k8s-secret` defaults to P-384 because the kubelet's probes are Go clients.

## From 0.3.0 to 0.4.0

Every change is additive or opt-in except the plugin ABI (rebuild your plugins), the quoting rule
for tokens (see Secrets), the controller tokens (see below) and the aggregator's loopback rule (see Aggregator). On a single box, the [solo bundle](12-deployment.md#one-box-the-solo-bundle)
runs all of it with one command, and `wayhouse-control` runs its controller, aggregator and UI as one process ([how](12-deployment.md#all-in-one-process-wayhouse-control)).

Opt-in: `--settings-dir` on each program lets the UI's Process flags page change their command-line
flags with a trial that goes back by itself ([how](12-deployment.md#process-flags-from-a-settings-file---settings-dir)).
Without the flag nothing changes.

### Upgrade order, in one place

1. Back up the controller's `--data-dir` (and, if you use sealed secrets, the key file: a lost
   key makes every stored secret unreadable).
2. Upgrade **every controller replica** (HA: one at a time, followers first). Until the last one
   runs 0.4.0 the leader refuses plugin installs, confirm-and-revert windows, stored UI data
   writes, feature-flag overrides, operator node tags and cluster secret writes (`409`).
3. Upgrade the aggregator, then the UI backend, then the proxies.
4. Only now write `schema_version: 4` into a config that uses `features:`, `enabled:` or
   `{ secret: name }`: an older proxy refuses it.
5. Rebuild and re-approve plugins (below).

### Enrollment codes and tunnel keys (new, opt-in)

`wayhouse-agent enroll` with a one-time code gives an origin a controller-made tunnel preshared
key ([how](12-deployment.md#enrolling-an-origin-agent-with-a-one-time-code)). Nothing changes
for an origin that does not enroll. Upgrade every controller replica first (the stored-data level
is now 7 and a mixed HA cluster refuses to mint or redeem), then every proxy, then enroll origins:
a 0.3.0 proxy ignores the key and cannot complete the handshake with an enrolled origin.
With `--auth-token`, an enrolled origin gets a token of its own (not the shared agent token), and
its key can be rotated without re-enrolling (`POST /peers/{name}/psk/rotate`, [how](11-backend-transport.md#rotating-the-key)).
An origin enrolled earlier keeps working on the shared token and cannot rotate until it
re-enrolls. Proxies, aggregators and UI processes enroll the same way (`wayhouse enroll`, `install --systemd`;
[roles and the signed step-up](12-deployment.md#enrolling-a-proxy-an-aggregator-or-a-ui)). Breaking
for the mint call: `POST /enrollments` takes `name` (the old `origin` still works) and a `role`.

### Aggregator: loopback `admin_url`s need `--instance-url-allow`

Breaking, security. Without `--instance-url-allow`, the aggregator used to accept an `admin_url`
whose host was the pushing connection's own IP. That included `127.0.0.1`: any local process could
push `http://127.0.0.1:<its own port>` and have the fan-out send the fleet-wide `--instance-token`
to it. The default rule now refuses a loopback host (`400` and a warning in the aggregator's log).

If your instances really are on the aggregator's own box (the solo bundle, a single-host compose),
list the range on purpose: `--instance-url-allow=127.0.0.0/8`. The solo systemd unit and both compose
files already do. Instances on other addresses are unaffected.

### Config schema

The config schema is now 4. Nothing changes for a document that does not use the new `features:`
section. To use it, set `schema_version: 4`, but only after every proxy that will receive the
document runs 0.4.0 (an older proxy refuses it).

### Plugin ABI 0.3 rebuilds

The plugin ABI is now 0.3. The host requires an exact `major.minor` match while the major is 0, so
a plugin built against ABI 0.1 is refused at upload:

```text
the plugin declares ABI 0.1, this host speaks 0.3
```

1. In the plugin's `Cargo.toml`, point `wayhouse-plugin-abi` at a 0.4.0 revision and rebuild.
   A plugin with literal capabilities needs no other change.
2. Upload the rebuilt module and approve it again: approvals are recorded against the module's
   sha256, so a rebuilt module is a new module.
3. Under HA, upgrade every controller before installing: the leader refuses plugin installs while
   a member reports a plugin support level below 7. The same holds for editing an install's
   config (`PUT /plugins/{id}/config`).

Plugins that are already installed keep their stored 0.1 module, which no longer loads: the
install stays listed, its status shows the ABI error as `last_error`, and it does not run. That
includes the ACME DNS plugin, so certificate issuance through it pauses until the rebuilt module is
installed. Install the rebuilt module, then delete the old install.

A plugin that wants operator-supplied values (a panel host, a node network) can now declare
options and capability bindings in a `wayhouse.plugin-manifest` section; see
[Install options and capability bindings](plugins.md#install-options-and-capability-bindings). The
official plugins (Pelican, `acme-dns-cloudflare`, `selftest`) are rebuilt in the plugins
repository.

### Config changes that can lock you out are applied on trial

A `POST /config` that changes `settings.admin.listen`, the admin token or TLS, `settings.gossip`
or a listener on the admin port now starts a 60 second window: unless you confirm the revision
(`POST /config/confirm/{revision}`), the controller re-submits the previous revision. A script
that makes such a change on purpose passes `confirm_within=0` (no window) or confirms. See
[Operations: confirm and revert](06-operations-observability.md). Under HA, upgrade every
controller first: a request that would start a window answers `409` while a member runs an older
build.

### Stored UI data

The controller now stores dashboards, custom themes, saved filters, the form layout override and the
deployment defaults (see [Stored UI data](ui-data.md)). Nothing to migrate. Under HA, upgrade every
controller before the first save: a write is refused (`409`) while a member runs an older build.

The web UI now opens on a **Dashboard** (a 12-column grid of widgets) instead of the Fleet page. A default dashboard shows until an operator customizes and saves one; nothing to migrate.

### Secrets

`settings.admin.auth_token` and `settings.gossip.psk` can be `{ secret: <name> }` (config schema 4).
The value lives sealed in the controller's cluster secret store (the Secrets page, or
`PUT /secrets/{name}`; names are `a-z`, `0-9` and `-`, values 8 to 4096 bytes) and is never
shown again. To use it:

1. Give the controller a key: `--secret-key-file <file>` (the same file as `--plugin-secret-key-file`,
   one base64 32-byte key per line, last one active, mode 0600). Without a key the controller
   refuses secret writes, and refuses plain HTTP on a non-loopback address once it holds a key
   (`--allow-insecure-secrets` overrides, for a private network).
2. Give every proxy that fetches its config from a controller the **same key file**
   (`--secret-key-file` or `WAYHOUSE_PLUGIN_SECRET_KEY`): the controller sends the value sealed and
   the proxy opens it. A proxy on a file config keeps its own store instead:
   `--secrets-file <path>` with `--secret-set NAME` (value on stdin), `--secret-delete NAME` and
   `--secret-list`.
3. Reference it: `auth_token: { secret: admin-token }`. The value is read at start and on every
   reload, so a rotated secret applies on `SIGHUP` without a restart (the old value and the old
   gossip key work for 10 more minutes). A reference that cannot be resolved stops the start, or rejects the reload,
   with a message naming the secret.

Plaintext values still work and are warned about. An unquoted all-digit or `true`/`false` token
(`auth_token: 1234567890123456`) is now refused with a "must be quoted" error: add quotes.

### Plugin registry and the plugins file

The Plugins page can install from a plugin registry ("From a registry" in the install wizard). A
fetch checks size, SHA-256 and the ABI, and checks the ML-DSA signature when the registry is the
official one (the official key is built in); an unsigned module needs an explicit confirm. A fetch
only uploads the module: capabilities are still approved by you. `registry_install` is a feature
flag, so it can be switched off.

Instead of clicking, a controller started with `--plugins --plugins-file plugins.yaml` can
reconcile its installs from a file (at start, on `SIGHUP`, every 30 s). The installs the file
creates are read-only in the UI and API (`409 managed_by_file`); the UI badges them and "Show file
plan" prints the dry run. Details: [plugins](plugins.md#the-plugins-file---plugins-file).

### Feature flags

A registry of named flags (`gossip_verdicts`, `sniffers`, `port_routes`, and others, see
[configuration](05-configuration.md)) with a `features:` config section and `GET /features` on the
proxy and the controller. Nothing to migrate: every flag defaults to on. Every flag is read by the
runtime (`wired` in `GET /features`); the emergency override layer (`PUT /features/overrides/{name}` on the controller) is documented in [configuration](05-configuration.md). Under HA, upgrade every controller before the first override (the UI data level is now 3, which also carries operator node tags).

### Parking items with `enabled: false`

Listeners, backend sources, resolvers, web sites and a listener's `rate_limit`, `geo` and
`per_source` blocks take `enabled: false` (config schema 4). The default is on, so nothing
changes for an existing file. Details in [configuration](05-configuration.md) ("Parking one
item"). Declare `schema_version: 4` only once every proxy that receives the document runs 0.4.0.

### Controller tokens: proxies and agents get their own

A controller started with `--auth-token` now refuses to start without a proxy token and an agent
token (`--proxy-token-file`, `--agent-token-file`; 16 bytes each, all three different). Proxies and agents used to present the admin
token, so one compromised edge box could submit config, install plugins and overwrite cluster
secrets. Now:

1. Generate two tokens (`openssl rand -hex 32`) and give every controller replica `--proxy-token-file`
   and `--agent-token-file` (see the next section: tokens are files now).
2. Point every `wayhouse` proxy's `--controller-token` and `--tunnel-controller-token` at the proxy
   token, and every `wayhouse-agent`'s `--controller-token` at the agent token.
3. Give the UI its own token too (`--ui-token-file` on the controller, the same file as the UI's
   `--controller-token-file`). It is optional: without it the UI keeps the admin token. With it a
   leaked UI host cannot read sealed secrets or tunnel keys, and every enrollment code it mints, `agent`
   codes too, needs the signed step-up. So a controller with `--ui-token` but no
   `--enroll-step-up-pubkey-file` cannot mint any code from the console (409): make the key first with
   `wayhouse-controller step-up init --generate` (see
   [deployment](12-deployment.md#enrolling-a-proxy-an-aggregator-or-a-ui)).
4. Keep the admin token for operators, slave controllers (`--parent-token`) and
   `wayhouse-certsync`.

The compose files, systemd units, k8s manifests and `deploy/solo/init.sh` already do this; an
existing `.env` needs `WAYHOUSE_PROXY_TOKEN`, `WAYHOUSE_AGENT_TOKEN` and `WAYHOUSE_UI_TOKEN` added. The exact route lists
are in [deployment](12-deployment.md#controller-tokens-admin-proxy-agent). Upgrade and reconfigure the
controllers first, then move proxies and agents to their tokens.

### Deploy layout

`deploy/compose` gains overlays: `compose.solo.yml` (the controller with `--plugins` and a sealed
secret key created once by a `keys` step, the proxy with the same key, nothing published beyond
the host loopback), `compose.solo-acme.yml` (adds `--acme`, staging CA by default; including it is
your acceptance of the CA's terms) and the existing `compose.web.yml` and `compose.tunnel.yml`.
`wayhouse-controller init --target compose` (what `sh deploy/solo/init.sh` now calls) writes random
tokens and a UI password into `deploy/compose/.env` (mode 0600, never overwrites) and a private CA
with the controller's and aggregator's certificates into `deploy/compose/tls/`; the solo bundle
serves https from them. An existing solo `.env` has no `WAYHOUSE_TLS_DIR`: run `init` in a new
directory and start the bundle from it, or add the certificates by hand. Without Docker, `deploy/systemd/` has the same units and a
`wayhouse-solo.target`. Compose hands the tokens to each container as Docker secrets and the units
use `LoadCredential=`, so no token is on a command line. See [deployment](12-deployment.md).

### Tokens and passwords are no longer command-line flags (breaking)

`--auth-token`, `--proxy-token`, `--agent-token`, `--ui-token`, `--ingest-token`, `--metrics-token`, `--instance-token`, `--parent-token`,
`--ha-token`, `--controller-token`, `--aggregator-token`, `--tunnel-controller-token`,
`--plugin-overlay-token` and `--ui-password` are gone: a value on the command line is visible in
`ps`, `/proc/<pid>/cmdline` and `docker inspect`. Each has a `--<name>-file PATH` flag instead (for
example `--auth-token-file`). A program finds each secret `<name>` in this order:

1. the file given with `--<name>-file`,
2. `$CREDENTIALS_DIRECTORY/<name>` (what systemd's `LoadCredential=<name>:<path>` provides),
3. the environment variable `WAYHOUSE_<NAME>` (`WAYHOUSE_AUTH_TOKEN`, `WAYHOUSE_UI_PASSWORD`, ...).

A file's trailing newline is dropped, and an empty value is an error. The `-file` flags are not
read from a settings file, like the other credentials. To migrate, write each value to a file (mode
0400, readable by the service user) and replace `--auth-token=$X` with `--auth-token-file=/path`.
Docker secrets (`/run/secrets/<name>`), Kubernetes secret volumes and `LoadCredential=` all produce
such files. `wayhouse-web-sync` used to take `--wayhouse-token` and `--metrics-token`; both flags are
gone. Use `--admin-token-file` and `--metrics-token-file` (or `$CREDENTIALS_DIRECTORY/admin-token`
and `web-sync-metrics-token`); the environment variables `WAYHOUSE_ADMIN_TOKEN` and
`WAYHOUSE_WEB_SYNC_METRICS_TOKEN` still work. `wayhouse-control` now refuses to start when its
credentials directory holds a token or password file that no program takes: name each one
`<program>-<flag>` (for example `ui-ui-password`).

The solo compose bundle also changes: the controller's and the aggregator's TLS keys now sit in
their own volumes (`solo-tls-controller`, `solo-tls-aggregator`), `solo-tls` holds only the CA, and
the `seed` step reads its token from the secret file. Recreate the stack after pulling (the old
`solo-tls` volume is cleaned up by the `keys` step).

### A token over plain http to a remote host is refused (breaking)

`wayhouse`, `wayhouse-agent`, `wayhouse-aggregator` and `wayhouse-ui` used to warn and carry on
when a bearer token was configured for a plain `http://` URL on a non-loopback host
(`--controller`, `--aggregator`, `--plugin-overlay-url`, `--tunnel-controller-url`,
`--controller-url`, `--aggregator-url`, `--parent-url`). They now refuse to start: anyone on the
path could read the token and act as that process. Use an `https://` URL, or, on a network that is
private by construction, pass `--allow-insecure-controller` (a warning is logged at start). It can
also be set in a settings file, like the other non-secret flags. A URL to loopback, and a URL with
no token, are unaffected. The solo bundle (compose and systemd) needs no flag: `wayhouse-controller
init` made a CA and certificates, the controller and aggregator serve them and the clients trust the
CA (`--ca-file`). The Kubernetes manifests are https too: they mount the `wayhouse-tls` Secret from
`wayhouse-controller init --target k8s-secret` (**create it before applying; an existing 0.3 install must add it**),
and only the aggregator keeps the flag. The demo Compose file (`docker-compose.yml` alone, with its `change-me`
values) is plain http on a private network and keeps the flag; `compose.solo.yml` is its https form.

The same rule now covers the controller's own calls: `--parent-url` with a `--parent-token`, every
`--ha-peers` entry and every address given to `POST /admin/ha/members` (the Raft token goes there;
a bare `host:port` is plain http), and the aggregator's `admin_url`s: with an `--instance-token`
the aggregator rejects at ingest a plain-http `admin_url` that is not loopback, so such an instance
disappears from the fleet view until it reports an `https://` URL or the aggregator gets
`--allow-insecure-controller`. The controller has the same `--allow-insecure-controller` flag now.
The Kubernetes aggregator sets it (node admin URLs are http); the HA overlay uses `https://` peers and
needs no flag. An HA cluster across hosts should use `https://` peer addresses.

**An existing Kubernetes HA cluster does not carry over.** Raft stores the member addresses at bootstrap and `--ha-peers` is read only then, so a cluster bootstrapped with `http://` peers keeps them while the replicas now serve only https, and it will not re-form (a rolling update also loses quorum while pods mix both). Recreate the cluster (delete the StatefulSet and its PVCs) or re-add each member with `--ha-join` and its `https://` address.

### What works on one instance

Every 0.4.0 feature works on a single controller and a single proxy: feature flags and node tags,
`enabled: false`, sealed secrets (key file on both), the plugin registry and the plugins file,
the UI data store, confirm-and-revert. HA only changes the upgrade order above.

## From 0.2.0 to 0.3.0

**The one step you cannot skip:** the controller's embedded database changed from `sled` to
`redb`, and there is **no migration**. A 0.3.0 controller refuses to start on a data
directory written by 0.2.0. You move that directory aside and start empty, then restore what
you need by hand ([Controller storage](#controller-storage-sled-to-redb)). Everything else in
0.3.0 is additive and opt-in.

### At a glance

| Area                      | 0.2.0         | 0.3.0                                                     | What you do                                                                                                                  |
| ------------------------- | ------------- | --------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------- |
| Controller database       | `sled`        | `redb` (`db.redb` in each database directory)             | **Breaking.** Move the old data directory aside, start empty, restore by hand ([below](#controller-storage-sled-to-redb)).   |
| Protocol                  | 1.1           | 1.2                                                       | Nothing: minors are additive, N and N-1 work together.                                                                       |
| Config schema             | 2             | 3 (adds `web:`)                                           | Upgrade every proxy before submitting a document that uses `web:` ([Config](#config)).                                       |
| Store format marker       | 1             | 1                                                         | Unchanged, but the engine under it changed. The marker does not detect the sled to redb switch; the directory check does.    |
| Plugin ABI                | 0.1           | 0.1                                                       | No bump. New imports are additive; the host still requires an exact minor match ([Plugins](#plugins)).                       |
| Sniffer ABI               | 0.1           | 0.1                                                       | Nothing.                                                                                                                     |
| Plugin support level (HA) | 3             | 4                                                         | Under HA, plugin installs and webhook changes wait until every member runs 0.3.0 ([HA](#ha-controllers)).                    |
| Container images          | six           | seven (adds `wayhouse-caddy`)                             | Pull `wayhouse-caddy` only if you use `web:`. The `wayhouse` image also carries `wayhouse-web-sync` and `wayhouse-certsync`. |
| Web sites through Caddy   | not available | `web:` config, `wayhouse-web-sync`, `wayhouse-caddy`      | Opt-in ([Web proxy](web-proxy.md)).                                                                                          |
| ACME certificates         | not available | controller `--acme`, `wayhouse-certsync`                  | Opt-in ([ACME](acme.md)).                                                                                                    |
| Plugin port routes        | not available | `port_routes` capability, `plugin_routes: { type: port }` | Opt-in ([Port routes](plugins.md#port-routes)).                                                                              |

Nothing in this release changes the data path's wire behaviour, the gossip frame
(`GOSSIP_VERSION` is unchanged, unlike 0.1.0 to 0.2.0) or the sniffer ABI.

### Before you start

Do these while the 0.2.0 controller is still running. All of them are plain reads.

1. **Save the current config.** `GET /config` returns the raw text of the active revision
   (header `X-Config-Revision`). Keep that file; it is what you submit again after the move.
   `GET /config/revisions` lists the history if you want to keep older revisions too; they
   are not restored by any command, you would have to submit them again yourself.
2. **Note the plugin installs, if you use `--plugins`.** `GET /plugins` lists every install
   with its name, module sha256, approved capabilities and `config`. Keep the module files.
   A secret value can never be read back, so have the original values (for example the
   Pelican API key) ready. Keep the **secret key file** (`--plugin-secret-key-file`, now also
   `--secret-key-file`) as well: it is not part of the database and you reuse it.
3. **Note the tunnel registrations, if you use the tunnel.** `GET /peers`, `GET /proxy-peers`
   and `GET /tunnel/addresses` show who is registered with which address.
4. **Stop depending on operator intent.** Drains, runtime backend edits and route hints sent
   through the controller's intent log are lost with the database. Reapply any you still need
   once the new controller is up.
5. **Pick a window.** Proxies and agents keep running on their last known configuration
   while the controller is down, so a short controller gap does not interrupt players. New
   registrations and config changes wait until the controller is back.

### Controller storage: sled to redb

0.3.0 stores everything the controller keeps in `redb` (pure Rust, one `db.redb` file per
database directory). Why: `sled` has had no stable release since 2021 and pulled in
unmaintained crates; the decision is ADR 32 in
[technology choices](09-technology-choices.md). Nothing was in production, so no importer
was written.

A directory counts as a `sled` database when it holds a `conf` or `db` entry and no
`db.redb`. A 0.3.0 controller that finds one stops with:

```text
<path> holds a sled database from a wayhouse build before 0.3.0; this build stores its data in redb and cannot read it (there is no migration): move the directory aside or delete it
```

It never changes the old directory, so you can go back to 0.2.0 with it (see
[Rollback](#rollback)).

#### What is lost, and how you get it back

The controller's `--data-dir` holds the root config store plus these subdirectories:
`intent`, `peers`, `proxy-peers`, `tunnel-addresses` and, under HA, `ha`. Plugin installs,
their sealed secrets and state live in the root store (standalone) or in `ha` (HA). Moving
the whole `--data-dir` aside is the simplest correct step, and the table is what that
costs.

| What was in the old database                                               | After starting empty                                                                                                                                                                                                                                                                |
| -------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Config revisions and the `current` pointer                                 | Gone, including history. The controller serves no config until you `POST /config` the file you saved. Revision numbers start again at 1.                                                                                                                                            |
| Operator intent log (drain, backend edits, route hints)                    | Gone. Reapply what you still need.                                                                                                                                                                                                                                                  |
| Backend and proxy registrations (`peers`, `proxy-peers`)                   | Rebuilt by themselves: every agent and tunnel proxy re-registers on its next cycle (default 30 s) and reappears in the registry.                                                                                                                                                    |
| Tunnel address book                                                        | Allocated afresh as owners re-register, so an owner can end up with a different address than before unless it pinned one (a pin is granted only if free). The interface moves to the new address without a restart and the other side follows ([docs/11](11-backend-transport.md)). |
| Plugin installs, approvals, plugin `state`, sealed secrets, webhook tokens | Gone. Upload and install each plugin again, approve its capabilities, set its secrets again and re-enable its webhook (a new token is shown once). The secret key file you kept is reused.                                                                                          |
| Raft log and cluster state (HA)                                            | Gone with the directory. The cluster is initialised again ([HA controllers](#ha-controllers)).                                                                                                                                                                                      |
| ACME sites, account, certificates                                          | Nothing to lose: ACME is new in 0.3.0.                                                                                                                                                                                                                                              |
| Proxy, agent and aggregator state                                          | Untouched. Agents keep their WireGuard key and saved address file; the aggregator holds nothing on disk. Only the controller used `sled`.                                                                                                                                           |

**Restart every proxy that follows the controller.** A proxy remembers in memory how far it
has read the controller's revision stream and asks only for newer revisions. A proxy that
stayed up through the move would ignore a fresh controller's revisions 1, 2, 3 until the
numbers pass the old position. Upgrading a proxy to 0.3.0 restarts it, which resets that
position and fetches the current revision at startup, so do the proxy upgrade after the
controller is restored and you need nothing extra.

#### Standalone controller

1. Complete [Before you start](#before-you-start).
2. Stop the 0.2.0 controller.
3. Move the data directory aside (do not delete it yet):

    ```sh
    mv /var/lib/wayhouse/controller /var/lib/wayhouse/controller.sled-0.2.0
    ```

    On Docker or Kubernetes this means pointing the volume at a new empty volume or
    directory, or removing the old one's contents after copying them.

4. Start the 0.3.0 controller with the same flags as before and the same `--data-dir`
   path (now empty). It creates `db.redb` files.
5. `POST /config` with the file you saved.
6. If you use plugins, install them again and set their secrets.
7. Upgrade proxies and agents ([Order of operations](#order-of-operations)).
8. When everything looks right, delete the `.sled-0.2.0` copy. Keep it until then: it is
   your rollback.

#### HA controllers

No rolling path has been tested for this change. The simplest route, since the whole tier
starts empty anyway, is to stop and restart the tier together:

1. Complete [Before you start](#before-you-start) on any member.
2. Stop **every** controller of the tier.
3. On **every** node move its `--data-dir` aside as above.
4. Start the nodes on 0.3.0 with the same `--ha-node-id`, `--ha-peers`, `--ha-token` and
   `--tunnel-network` as before (a fresh cluster initialises exactly like a first install,
   see [deployment](12-deployment.md)).
5. `POST /config`, reinstall plugins and secrets, as for a standalone controller.

Two facts that matter here:

- The sled-shaped data cannot be handed from an old node to a new one, so mixing old and new
  members in one Raft group is not a goal. A 0.3.0 member cannot open its old directory.
- The documented node replacement (remove the member, start a node with an empty directory
  and `--ha-join`, add it; it catches up from the leader's snapshot) is the mechanism a
  rolling attempt would use. It is not covered by a test against 0.2.0 leaders, so treat it as
  a rehearsal if you try it. Because the data is not migrated, plan for the tier to be empty
  of everything outside the Raft group.

Under HA the new **plugin support level is 4**. A leader refuses a new plugin install or
webhook change with `503`, and does not commit a port route set, until every member answers
`/raft/whoami` with level 4; a member that does not answer blocks too. ACME writes have the same kind of gate.
Finish upgrading every replica before you touch plugins or turn on ACME
([Plugins](plugins.md#high-availability)).

### Order of operations

The general order in [Upgrading a fleet](upgrading.md#order-of-operations) still applies. For
this release:

1. Aggregator and UI. Nothing stateful; they only need their new image.
2. Controllers: the storage step above. Leaf `slave` tiers first, root last, each tier
   completely before its parent.
3. Proxies and agents, a few at a time (drain, upgrade, rejoin). Proxies must be restarted
   after the controller was reset, see above.
4. New config fields and new features, **only after every proxy runs 0.3.0**: `web:`,
   `plugin_routes: { type: port }`, and anything that depends on them.

### Config

- **`schema_version: 3` and `web:`.** The `web:` section is a schema 3 field. A 0.2.0 proxy
  cannot parse it. The controller refuses (`422`, naming the lowest live proxy maximum) a
  document that needs schema 3 while any live proxy still reports 2, so submit it after the
  last proxy is upgraded.
- **`plugin_routes: { type: port }` is not gated by the schema version.** The field
  `plugin_routes` is schema 2, and a 0.2.0 proxy only knows `type: sni` and `type: sniffer`
  on TCP listeners. A document with `type: port` (or `plugin_routes` on a UDP listener) is
  rejected by a 0.2.0 proxy, which keeps its previous configuration and logs why. Upgrade
  every proxy first; the controller does not check this for you.
- **Nothing existing is removed or renamed** in the config schema between the two tags, so a
  0.2.0 config should load unchanged on 0.3.0. Run `wayhouse --check` on it before the
  upgrade to be sure.
- `deploy/config.example.yaml` has a commented `web:` block as a starting point.

### Web sites through Caddy (new, opt-in)

Skip this unless you want to publish HTTP(S) sites through the same entry node.

- Add the `web:` section to the config (schema 3), a `web` pool with `proxy_protocol: v2`
  and a listener (or `sni` route) that sends 80 and 443 to it. The fields are in
  [Configuration](05-configuration.md); the behaviour is in [Web proxy](web-proxy.md).
- Run **`wayhouse-web-sync`** (a binary inside the `wayhouse` image, started with
  `entrypoint: /usr/local/bin/wayhouse-web-sync`) next to `wayhouse` and a Caddy. Without
  a `web:` section it sends nothing and Caddy keeps its base configuration.
- Use the **`wayhouse-caddy`** image (stock Caddy 2.11.9 built with a patched Go,
  `golang.org/x/net` and `klauspost/compress`, without `curl`, uid 65532, high ports, no capabilities) rather than the upstream
  `caddy` image. Recipes: [`deploy/compose/compose.web.yml`](../deploy/compose/compose.web.yml),
  [`deploy/k8s/overlays/web-gateway/web-gateway.yaml`](../deploy/k8s/overlays/web-gateway/web-gateway.yaml).
- Caddy's own ACME is off; certificates come from files or from controller ACME
  (`wayhouse-certsync`). Running Caddy's built-in ACME next to the sync is not supported.
- First release is hostname-only routing; the real WireGuard path through Caddy is covered by
  the tunnel CI job, not by the Caddy end-to-end test.

### ACME certificates (new, opt-in)

Skip this unless you want the controller to issue certificates.

- Off by default. Start the controller with `--acme --acme-ca <letsencrypt-staging|letsencrypt|URL>
--acme-accept-tos`, plus `--plugins` and a secret key file (`--secret-key-file`, alias of
  `--plugin-secret-key-file`). `--acme-ca` has no default on purpose; try
  `letsencrypt-staging` first. CAs that need external account binding take
  `--acme-eab-kid` and `--acme-eab-hmac-key-file`.
- DNS-01 goes through a DNS-provider plugin using the `on_acme_dns` trigger. The first one is
  `acme-dns-cloudflare` in the plugins repository. HTTP-01 is also supported, with
  `wayhouse-web-sync --acme-challenge-upstream` forwarding the challenge path.
- Gateways fetch certificates with **`wayhouse-certsync`** (binary in the `wayhouse` image,
  started with `entrypoint:`) and a per-gateway token shown once by `POST /acme/gateways`.
- The `acme` cargo feature of `wayhouse-controller` is on by default; build with
  `--no-default-features` to leave issuance out. The ACME routes then answer that ACME is
  not enabled, and `--acme` refuses to start.
- **Key rotation covers the ACME keys.** Rotating the cluster secret key re-encrypts plugin
  secrets with `POST /admin/plugins/secrets/rewrap`; the ACME account and certificate keys are
  re-encrypted by a separate `POST /admin/acme/rewrap`. Do both before you remove the old key
  from the key file. (A bug that left the ACME keys behind was fixed before this release, #413.)
- **Bundle endpoint rate limit.** `GET /acme/bundles` and `GET /acme/bundles/{site}` count
  requests per source address (an IPv6 address by its /64) before the token is checked: a
  source that used its burst of 20 and then asks faster than 5 per second gets `429` with
  `Retry-After: 1`. A gateway polling about once a minute never notices;
  `wayhouse-certsync` tries the next controller on a `429`. Controllers behind a reverse proxy
  or NAT share one budget per address, see [acme.md](acme.md).
- A plain-HTTP, non-loopback controller listener refuses to start with `--acme` unless you
  pass `--allow-insecure-secrets` (the flag now covers `--acme` as well as `--plugins`
  secrets). Serve TLS instead.

Full reference and operations: [Certificates (ACME)](acme.md).

### Plugins

- **The plugin ABI is still 0.1.** The host requires an exact minor match while the major is
  0, so a module built for ABI 0.1 keeps loading on 0.3.0. The new imports
  (`port_routes_set`, `port_routes_get`, `acme_dns_result`) and the new `on_acme_dns`
  trigger are additive: modules that do not use them are unaffected, and a module that
  imports them fails to link on an older host and is refused at install, with no ABI bump.
- **Port routes** (for games without a hostname, UDP included): an operator approves a
  `port_routes` capability (ports, protocols, backend networks, `max_entries`); the **host**
  allocates the entry port per stable key, keeps it stable when the backend moves and
  honours an optional `prefer` hint when it is free and inside the approval. A port a key
  releases, or a deleted install releases, is quarantined for **24 hours**. Entries that find
  no free port are listed as `exhausted`. The Plugins page of the UI lists every entry port,
  entry port first. On the proxy side a listener opts in with
  `plugin_routes: { type: port }` over a port range (one listener per protocol); you open
  that range in the firewall once. Details: [Port routes](plugins.md#port-routes) and the
  design.
- **Pelican plugin** (plugins repository): changes since 0.2.0 are optional port routes (the
  server's uuid is the key, the allocation port the `prefer` hint), an optional
  `backend_ports` limit in the install's `config` (set it: `routes.backends` limits addresses,
  not ports), a re-read when the panel's server total changes between pages, and an optional
  webhook that only triggers an immediate reconcile. The plugin is built **per deployment**
  from your own `caps.json`; see its README. A Pelican module that declares `port_routes`
  needs a 0.3.0 host.
- **Secret key flag name.** `--secret-key-file` is the new preferred name of
  `--plugin-secret-key-file`; the old name, and `WAYHOUSE_PLUGIN_SECRET_KEY`, keep working.

### Images and binaries

- The `wayhouse` image now also contains `wayhouse-web-sync` and `wayhouse-certsync`. They do
  nothing unless you start them (the image's entrypoint is still `wayhouse`).
- New image `ghcr.io/wayhouse-proxy/wayhouse-caddy` (see above). A release publishes **seven**
  multi-arch images; they are public and need no login.
- `BIN_SOURCE=prebuilt` builds expect `wayhouse-web-sync` and `wayhouse-certsync` in
  `deploy/prebuilt/` as well.

### Smaller changes you may notice

- **Dependencies patched.** The `rustls` and `wasmtime` advisories were fixed and the
  Caddy image is built with a patched Go toolchain. No operator action.
- **UDP send path.** The per-call heap allocations on the UDP send path were removed
  (a performance change, no config or behaviour change).
- **`wayhouse-web-sync` refuses an insecure admin token.** With a token set, a plain-http,
  non-loopback `--wayhouse-admin` is refused unless `--allow-insecure-secrets` is given.
- **Hostnames in `web.sites[].hosts`** get the usual 63 and 253 character and hyphen-edge
  rules, and a site has at most 100 names.
- **ACME CA hosts with a label starting `test`** (such as `test-api.pki.goog`) count as
  untrusted like `staging`.
- **Certsync** no longer downgrades to an older certificate, fetches a deleted or truncated
  PEM again, and runs `--reload-cmd` once at startup.

### Rollback

Going back to 0.2.0 is possible only if you kept the old data directory:

1. Stop the 0.3.0 controller.
2. Move its (redb) data directory aside and put the `.sled-0.2.0` directory back.
3. Start the 0.2.0 controller. Anything submitted to the 0.3.0 controller, such as config
   revisions, registrations, plugin installs or ACME state, is not in that copy and has to be
   redone.
4. Remove `web:`, `plugin_routes: { type: port }` and anything else new from the config
   before a 0.2.0 proxy receives it; older proxies reject what they cannot parse and keep
   their previous configuration.

I could not run a 0.2.0 binary against a directory that 0.3.0 created, so the reverse
direction (an old build pointed at a redb directory) is not described: always go back through
the saved sled directory.

### Troubleshooting

| You see                                                                                        | It means                                                                    | What to do                                                                                                                        |
| ---------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------- |
| `<path> holds a sled database from a wayhouse build before 0.3.0 ... move the directory aside` | The controller found a 0.2.0 data directory (`conf` or `db`, no `db.redb`). | Follow [Controller storage](#controller-storage-sled-to-redb). Never delete it before the new controller is restored and checked. |
| `could not acquire lock: <path> is open elsewhere`                                             | Another controller process holds the redb file open.                        | Stop the other process; there is one writer per database.                                                                         |
| The controller is up but proxies run an old config and ignore new revisions                    | The proxy kept its old position in the revision stream.                     | Restart the proxy ([why](#what-is-lost-and-how-you-get-it-back)).                                                                 |
| `GET /config` answers `404` after the move                                                     | The new controller has no config yet.                                       | `POST /config` with the file you saved.                                                                                           |
| `422` naming a proxy's maximum on `POST /config` with `web:`                                   | A live proxy still reports config schema 2.                                 | Upgrade that proxy first.                                                                                                         |
| A 0.2.0 proxy logs a `plugin_routes` error and keeps its config                                | The config uses `type: port`, which only 0.3.0 parses.                      | Upgrade every proxy before using it.                                                                                              |
| `503` on a plugin install or webhook change under HA                                           | A member does not report plugin support level 4 (older build or no answer). | Finish upgrading the tier, then retry.                                                                                            |
| Plugin installed but doing nothing after the move                                              | Installs and secrets did not survive.                                       | Reinstall, approve, set the secrets again.                                                                                        |
| `429` with `Retry-After: 1` on `/acme/bundles`                                                 | One source address used up its request budget.                              | Poll less often, or expect it when several gateways share one NAT address.                                                        |
