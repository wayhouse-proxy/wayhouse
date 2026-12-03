# systemd units for a solo box

The same bundle as `deploy/compose/compose.solo.yml`, without containers: controller (plugins and
a sealed secret store), aggregator, UI and the proxy, all on loopback. Reference only, like the
rest of `deploy/`; [`docs/12-deployment.md`](../../docs/12-deployment.md) ("One box") has the
walk-through.

```sh
# binaries (from a release or `cargo build --release`) in /usr/local/bin:
#   wayhouse wayhouse-controller wayhouse-aggregator wayhouse-ui
sudo install -m 0644 deploy/systemd/wayhouse.sysusers /etc/sysusers.d/wayhouse.conf
sudo systemd-sysusers
sudo install -d -m 0755 /etc/wayhouse
sudo wayhouse-controller init --target systemd   # tokens in /etc/wayhouse/credentials, CA and certificates in /etc/wayhouse/tls; prints no secret
sudo install -m 0644 deploy/systemd/*.service deploy/systemd/*.target /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now wayhouse-solo.target
```

**One process instead of three:** `sudo wayhouse-controller init --target systemd --control`, install
`wayhouse-control.service`, `wayhouse-solo-control.target` and `wayhouse.service.d/control.conf`, and
enable `wayhouse-solo-control.target` (it conflicts with `wayhouse-solo.target`). One certificate,
`control.pem`, serves the controller and the aggregator; the binary is `wayhouse-control`. See
[`docs/12-deployment.md`](../../docs/12-deployment.md#all-in-one-process-wayhouse-control).

**Web front door (optional):** `wayhouse-caddy.service`, `wayhouse-web-sync.service` and `wayhouse-certsync.service`
are not part of the solo target; install and enable them as [`docs/web-proxy.md`](../../docs/web-proxy.md#without-containers)
describes.

The UI is at <http://127.0.0.1:9903>. Both UI units serve the built frontend from
`/usr/share/wayhouse/web`: copy the build output there (`make ui` builds `web/dist`; the container
images carry it as `/web`), or every page is a 404. The password is in
`/etc/wayhouse/credentials/ui-password`. The first proxy config goes in through the UI (Settings) or
`curl --cacert /etc/wayhouse/tls/ca.pem --data-binary @wayhouse.yaml -H "Authorization: Bearer $TOKEN" https://127.0.0.1:9901/config`.
The CA is ML-DSA-65: with a `curl` built on OpenSSL older than 3.5, use a newer `curl` or run `init` with `--key-algorithm p384`.

The controller serves **https** with the certificate `init` made (its key is a credential, `%d/tls-key`),
and the UI and the proxy trust `/etc/wayhouse/tls/ca.pem`, so no `--allow-insecure-*` flag is needed.
The aggregator stays on loopback http, which the plain-http guard allows. A name other hosts reach the
controller by goes in with `init --san NAME`; the controller's fingerprint (public) is printed by `init`
for `wayhouse-agent enroll --pin`.

`wayhouse-keygen.service` creates `/var/lib/wayhouse/secret.keys` once and never replaces it. **Back it
up with the controller's data**: without it every stored secret is unreadable.

The units pass each token to its program as a systemd credential (`LoadCredential=`): the program
reads `$CREDENTIALS_DIRECTORY/<name>`, so no token is ever on a command line or in the environment.
