---
title: Tokens and secrets
description: Where each binary reads its tokens from, the --*-token-file flags, and how to generate a first set with the controller's init command.
sidebar:
    order: 2
---

wayhouse binaries never take a token or password as a command-line value, because that value would show up in `ps`, `/proc/<pid>/cmdline` and `docker inspect`. Every secret has the same three sources.

## The lookup order

For a secret called `<name>` (for example `auth-token`), the first source that exists wins:

1. the file named by `--<name>-file`,
2. `$CREDENTIALS_DIRECTORY/<name>`, which is what systemd's `LoadCredential=` provides,
3. the environment variable `WAYHOUSE_<NAME>` with dashes turned into underscores (for example `WAYHOUSE_AUTH_TOKEN`).

A trailing newline in a file is dropped. An empty secret is an **error**, never "no secret", so a mis-mounted file cannot switch authentication off by accident.

## Change a token without a restart

The programs read their token and password files again every 60 seconds (`WAYHOUSE_SECRET_REFRESH_SEC` sets a shorter interval). The OIDC client secret of `wayhouse-ui` is the exception: it is read once, at start. An environment variable is always read once, and so is a path that is not a regular file, such as a pipe. systemd does not change a credential while the service runs, so a credential loaded with `LoadCredential=` still needs a restart. Keys, certificates and one-time values such as `--ha-join-proof-file` are not tokens, and this section is not about them.

A new value takes over after two reads in a row agree. For five more intervals the program still sends the old value, and for ten it still accepts it, so that the programs sharing a token need not change at the same moment. `wayhouse-certsync` is the exception: the controller issues its token, so it sends a new one at once. `wayhouse-agent` tries the old value first and sends the new one when the old is refused, because re-enrolling an origin ends its old token at once. Everyone who shares a token therefore has to get the new one within four intervals: a program needs two reads, so one can be a whole interval later than another to take a value they got at the same time. The windows are counted in intervals, so give every program that shares a token the same `WAYHOUSE_SECRET_REFRESH_SEC`; one with a shorter interval drops the old value while the others still send it. Wait ten intervals before you change the same token again: a second change drops the oldest value at once.

The login password of `wayhouse-ui` (`--ui-password-file`) has no such window: once the new one is taken over, the old one is refused. Sessions that are already open stay until they expire or the UI restarts.

A proxy takes a new `settings.admin.auth_token` on a reload and accepts the old one for 600 seconds.

An enrolled node is given the newest value the controller holds. The controller's admin, proxy, agent and UI tokens must still differ after a change, or the change is refused. HA replicas must all get a new `--auth-token-file` or `--ha-token-file` within four intervals of each other. Do not enroll a controller or an aggregator until five intervals after the last program took a new token: a new node gets only the new value, and the others may still send the old one.

A file that is empty or missing leaves the last good value in place, and so does a value that is too short for a token the program checks. A token the program only sends, such as `--controller-token-file` on a proxy, has no length check: a truncated value is taken. A failed read is logged, and counted in `wayhouse_secret_refresh_failures_total` (`wayhouse-agent` and `wayhouse-certsync` serve no metrics, so they only log it).

To revoke a leaked token at once, change it and restart every program that holds it, both those that accept it and those that send it. A restarted program accepts only the new value, and a program that was not restarted keeps sending the old one, and is refused, for up to seven intervals. With several HA replicas, restart them all together.

A leaked **admin** token needs two more steps, because what was made with it outlives it. Revoke open enrollment codes, and any spent code you do not recognise, which also revokes the token it produced (see [Revoke a code](../operate/enroll-a-node.md#revoke-a-code-and-sign-a-mint)). Then check the origins on `/tunnel` and remove those you do not know. If an unknown aggregator code was redeemed, change the ingest token too.

A stream that is already open, such as `/config/subscribe`, was checked when it began. It keeps running after its token is revoked, until the controller restarts.

A controller that became a child through `POST /admin/adopt` keeps the parent token it was given then. After the parent's token changes, restart it with `--role slave`, `--parent-url` and `--parent-token-file`, or it stops getting updates once its stream drops.

For an ordinary change, do not restart replicas one by one until five intervals after the last one took the new token: a restarted replica refuses the old value, which the others still send until then.

## Read a token from Vault or OpenBao

Where a program takes a token or password file, it also takes a reference: `--<name>-file vault://<mount>/<path>#<field>` names one field of a secret in a KV version 2 engine. The mount is the first part of the path. `--oidc-client-secret-file` does not.

```sh
export WAYHOUSE_VAULT_ADDR=https://vault.example:8200
export WAYHOUSE_VAULT_TOKEN_FILE=/run/vault/token
wayhouse-aggregator --auth-token-file 'vault://kv/wayhouse/aggregator#auth_token' ...
```

| Setting                               | What it is                                                            |
| ------------------------------------- | --------------------------------------------------------------------- |
| `WAYHOUSE_VAULT_ADDR`                 | The server, `https://`. Plain `http://` is accepted on loopback only. |
| `WAYHOUSE_VAULT_NAMESPACE`            | The namespace, if your server uses them.                              |
| `WAYHOUSE_VAULT_CA_FILE`              | Extra CA certificates to trust for the server.                        |
| `vault-token`                         | The login token, or                                                   |
| `vault-role-id` and `vault-secret-id` | an AppRole login, at the default `approle` mount.                     |

The login itself cannot come from Vault. Give each of `vault-token`, `vault-role-id` and `vault-secret-id` the same way as any secret: a file named by `WAYHOUSE_VAULT_TOKEN_FILE`, `WAYHOUSE_VAULT_ROLE_ID_FILE` or `WAYHOUSE_VAULT_SECRET_ID_FILE`, a systemd credential of that name, or the variable itself: `WAYHOUSE_VAULT_TOKEN`, `WAYHOUSE_VAULT_ROLE_ID` or `WAYHOUSE_VAULT_SECRET_ID`. `wayhouse-control` accepts the `WAYHOUSE_VAULT_` variables, although it refuses other tokens from the environment. A token file is read again each time, so an agent can renew it. wayhouse does not renew tokens itself. systemd does not change a credential while the service runs, so give a token that expires as a normal file with `WAYHOUSE_VAULT_TOKEN_FILE`, or updates stop when it does (the program keeps the last values and logs a warning).

With AppRole the process logs in once for all its references, and again when the login runs out, so the SecretID must allow repeated logins: a single-use one works only until the first login expires. If a read is still refused after a new login, for example because the policy does not allow it, the next login for that reason waits 10 minutes.

### Set up Vault for one program

This gives the aggregator its two tokens from Vault. The commands were checked with Vault 2.2.3; OpenBao has the same ones as `bao`, which we have not run. You need a Vault login that may create engines, policies and roles.

```sh
vault secrets enable -path=kv kv-v2
vault kv put kv/wayhouse/aggregator \
  auth_token="$(openssl rand -hex 32)" ingest_token="$(openssl rand -hex 32)"

echo 'path "kv/data/wayhouse/aggregator" { capabilities = ["read"] }' |
  vault policy write wayhouse-aggregator -

vault auth enable approle
vault write auth/approle/role/wayhouse-aggregator \
  token_policies=wayhouse-aggregator token_ttl=1h token_max_ttl=4h

umask 077
vault read -field=role_id auth/approle/role/wayhouse-aggregator/role-id > role-id
vault write -f -field=secret_id auth/approle/role/wayhouse-aggregator/secret-id > secret-id
```

The policy path has `data/` after the mount, although the reference does not. Then start the program with the two files:

```sh
export WAYHOUSE_VAULT_ADDR=https://vault.example:8200
export WAYHOUSE_VAULT_ROLE_ID_FILE=$PWD/role-id
export WAYHOUSE_VAULT_SECRET_ID_FILE=$PWD/secret-id
wayhouse-aggregator \
  --auth-token-file 'vault://kv/wayhouse/aggregator#auth_token' \
  --ingest-token-file 'vault://kv/wayhouse/aggregator#ingest_token'
```

Give each program its own role and policy, so that it can read only what it uses.

### Change a token that lives in Vault

Change one field with `vault kv patch`, which keeps the others:

```sh
vault kv patch kv/wayhouse/aggregator auth_token="$(openssl rand -hex 32)"
```

Every program that reads the field takes the new value within two intervals, and the windows under [Change a token without a restart](#change-a-token-without-a-restart) apply. Programs that share a token should read the same field. If each has its own copy, change all copies within four intervals.

A reference is followed like a file: a new version of the secret takes over as described above. If the server cannot be reached at start, the program does not start. Later, it keeps the last value. The server must speak TLS 1.3, and redirects are not followed, so point the address at a server that forwards to the active node (the default).

## Token files by binary

| Flag                             | Used by                   | The token is for                                                                                                                                             |
| -------------------------------- | ------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `--aggregator-token-file`        | `wayhouse`, `wayhouse-ui` | What the proxy presents on every push to `--aggregator`, or what the UI presents to `--aggregator-url`, when the aggregator has its own `--auth-token-file`. |
| `--instance-token-file`          | `wayhouse-aggregator`     | What the aggregator presents when it fans a command out to each proxy's admin API (`settings.admin.auth_token`). A separate secret from `--auth-token-file`. |
| `--plugin-overlay-token-file`    | `wayhouse`                | What the proxy presents to `--plugin-overlay-url`, if the controller requires one.                                                                           |
| `--tunnel-controller-token-file` | `wayhouse`                | What the proxy presents to `--tunnel-controller-url`. See [Reach origins over WireGuard](../pools/wireguard-tunnel.md).                                      |
| `--ha-join-proof-file`           | `wayhouse-controller`     | The join proof that came with a controller replica's enrollment code. See [Enroll a node](../operate/enroll-a-node.md).                                      |

The environment variables follow the rule above: `WAYHOUSE_AGGREGATOR_TOKEN`, `WAYHOUSE_CONTROLLER_TOKEN` (the token a UI or node uses to reach the controller) and `WAYHOUSE_INGEST_TOKEN` (the telemetry token the controller hands to an enrolled aggregator or proxy, the same secret as the aggregator's `--ingest-token-file`) all name a secret the same way.

Bearer tokens are only sent over `https://`. Plain `http://` to a host that is not loopback is refused unless you pass `--allow-insecure-controller`, which is meant for a network that is private by construction. HA replicas have their own flag, `--allow-insecure-ha`. A request to the same machine (`localhost`, `127.0.0.0/8`, `::1`) never goes through `HTTP_PROXY`, `HTTPS_PROXY` or `ALL_PROXY`, so a token sent over plain `http://` does not leave it.

## Generate a first set of secrets

`wayhouse-controller init` creates the secrets and certificates for a first controller. The `--target` decides where they go:

| Target       | Writes                                                                                         |
| ------------ | ---------------------------------------------------------------------------------------------- |
| `systemd`    | Credential files for `LoadCredential=` plus the certificates. Needs no Docker.                 |
| `compose`    | An env file for `docker compose` plus the certificates.                                        |
| `k8s-secret` | Secret manifests on stdout, or in the file named by `--output` (mode 0600, never overwritten). |

| Flag                | What it does                                                                                                                                                                                                                |
| ------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `--dir`             | Base directory. Default `/etc/wayhouse` for `systemd` and the current directory for `compose`.                                                                                                                              |
| `--credentials-dir` | `systemd` only: the credentials directory, instead of `<dir>/credentials`.                                                                                                                                                  |
| `--env-file`        | `compose` only: the env file to write, instead of `<dir>/.env`.                                                                                                                                                             |
| `--tls-dir`         | The certificate directory, instead of `<dir>/tls`.                                                                                                                                                                          |
| `--san`             | An extra DNS name or IP the certificates must be valid for. Repeat it. `localhost`, `127.0.0.1`, `::1` and the target's own service names are always included.                                                              |
| `--namespace`       | `k8s-secret` only: the namespace of the Secrets and of the service names in the certificates. Default `wayhouse`.                                                                                                           |
| `--control`         | Lay out for `wayhouse-control` (controller, aggregator and UI in one process): one `control.pem` valid for all three.                                                                                                       |
| `--key-algorithm`   | The signature algorithm of the CA and its certificates: `ml-dsa-65` (post-quantum; the default) or `p384` for clients whose TLS stack cannot verify ML-DSA yet. `k8s-secret` defaults to `p384` (see the deployment guide). |

## Cluster secrets in the console and API

Secrets that a config refers to as `{ secret: name }` are sealed by the controller. The console page `/settings/secrets` and the API show **names, key ids and times, and never values**.

| Request                      | Role  | What it does                                                                                 |
| ---------------------------- | ----- | -------------------------------------------------------------------------------------------- |
| `GET /api/secrets`           | admin | The secret names with their key id and when each was set.                                    |
| `PUT /api/secrets/{name}`    | admin | Seals a new value. The body carries the value, and the UI backend neither logs nor keeps it. |
| `DELETE /api/secrets/{name}` | admin | Removes the secret.                                                                          |
| `POST /api/secrets/rewrap`   | admin | Re-seals the cluster secrets under the current key, as a step of a key rotation.             |

The sealed form that proxies fetch is not reachable through the UI.

## Keep secrets in an external store

Apart from [Vault and OpenBao](#read-a-token-from-vault-or-openbao), wayhouse does not talk to a secret store itself. It does not need to: every secret it takes is a file, a systemd credential or an environment variable, so a tool that fetches from your store can hand it over. The store's own login then stays with that tool, not with wayhouse.

Two things hold for every tool below:

- **A new token may need a restart.** Apart from the cases in [Change a token without a restart](#change-a-token-without-a-restart), tokens and passwords are read once, at start, so have the tool restart the program when a value changes.
- **Keep files private.** `wayhouse-certsync` and the cluster keyring (`--secret-key-file`) refuse a file that group or others can read.

### Vault Agent or OpenBao Agent, with systemd

[Vault Agent templates](https://developer.hashicorp.com/vault/docs/agent-and-proxy/agent/template) render a secret into a file. Set `perms`, because a new file is otherwise created with mode 0644. For a KV version 2 secret at `kv/wayhouse`:

```hcl
template {
  contents    = "{{ with secret \"kv/data/wayhouse\" }}{{ .Data.data.controller_token }}{{ end }}"
  destination = "/run/vault-agent/controller-token"
  perms       = "0600"
  exec {
    command = ["systemctl", "try-restart", "wayhouse.service"]
  }
}
```

Then pass the file to the service as a credential with the secret's name, and the program finds it without a flag:

```ini
[Service]
LoadCredential=controller-token:/run/vault-agent/controller-token
```

systemd reads credentials when the service starts, so the restart in `exec` is what picks up a new value. The agent checks a KV secret for changes every 5 minutes unless you set [`static_secret_render_interval`](https://developer.hashicorp.com/vault/docs/agent-and-proxy/agent/template). The user the agent runs as needs permission to restart the service.

### External Secrets Operator, on Kubernetes

The [External Secrets Operator](https://external-secrets.io/) copies values from your store into a Kubernetes `Secret`. The manifests in `deploy/k8s` read their tokens from the Secret `wayhouse-tokens`, so let the operator create it. Give the entry in your store the same keys as `deploy/k8s/base/10-secrets.example.yaml`:

```yaml
apiVersion: external-secrets.io/v1
kind: ExternalSecret
metadata:
    name: wayhouse-tokens
    namespace: wayhouse
spec:
    refreshInterval: 1h
    secretStoreRef:
        name: my-store # your SecretStore
        kind: SecretStore
    target:
        name: wayhouse-tokens
        creationPolicy: Owner
    dataFrom:
        - extract:
              key: wayhouse
```

Restart the workloads after a value changes (`kubectl -n wayhouse rollout restart ...`), or let a tool that watches Secrets do it.

### SOPS

To keep an encrypted file next to your deployment, store the values under their environment names (`WAYHOUSE_CONTROLLER_TOKEN: ...`) and start the program with [`sops exec-env`](https://getsops.io/docs/usage/advanced/):

```sh
sops exec-env secrets.enc.yaml 'wayhouse --controller https://controller.example:9901'
```

`wayhouse-control` refuses these shared names. Give it files instead.

## Related

- [Protect a listener](protect-a-listener.md) for limits and filters on the data path.
- [Enroll a node](../operate/enroll-a-node.md) to hand a node its secrets with a one-time code instead.
