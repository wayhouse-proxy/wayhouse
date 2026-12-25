---
title: Run a replicated controller
description: Three controller replicas with Raft, how to add and remove one, and how to move a single controller to HA.
sidebar:
    order: 8
---

One controller is enough for many fleets: while it is down, proxies keep forwarding with the
configuration they have, and only changes wait. When that is not enough, run three replicas.
They keep config revisions, registries, secrets, plugin installs and certificates in step with
Raft, and need two of the three to accept a write.

## Start a cluster

Give every replica its own id, the same list of all replicas and the same secret for the
replica-to-replica routes:

```sh
wayhouse-controller --listen 0.0.0.0:9901 \
  --ha-node-id 1 \
  --ha-peers 1=https://ctl-1.internal:9901,2=https://ctl-2.internal:9901,3=https://ctl-3.internal:9901 \
  --ha-token-file /etc/wayhouse/ha-token \
  --tls-cert /etc/wayhouse/tls/ctl-1.pem --tls-key /etc/wayhouse/tls/ctl-1-key.pem \
  --ca-file /etc/wayhouse/tls/ca.pem \
  --auth-token-file /etc/wayhouse/auth-token \
  --proxy-token-file /etc/wayhouse/proxy-token --agent-token-file /etc/wayhouse/agent-token
```

The replicas must share the three API tokens. Point proxies and the console at any replica, or
at a load balancer in front of them: a follower forwards writes to the leader.

| Flag                   | What it does                                                                                                                                                                            |
| ---------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `--ha-node-id`         | This replica's number in the cluster.                                                                                                                                                   |
| `--ha-node-id-file`    | Read the number from a file instead (`ha-node-id`, which `enroll` writes).                                                                                                              |
| `--ha-peers`           | Every replica as `id=host:port` or `id=https://host[:port]`, identical everywhere. Read only when the cluster is first set up.                                                          |
| `--ha-token-file`      | Required with `--ha-peers` or `--ha-join`. At least 16 bytes, and different from the API tokens.                                                                                        |
| `--ha-join`            | Start empty and wait to be added. For a new or replacement replica. Never together with `--ha-peers`.                                                                                   |
| `--ha-advertise`       | With `--ha-join`: the address the others reach this replica on. Set by `enroll` / `install --systemd`.                                                                                  |
| `--ha-join-via`        | With `--ha-join`: the URL of a running replica to ask to add this one.                                                                                                                  |
| `--ha-join-proof-file` | The proof that came with a controller [enrollment code](enroll-a-node.md).                                                                                                              |
| `--ha-import-source`   | Only when moving several controllers with their own data to HA: which one's data to keep, or `none`. Same value on every replica.                                                       |
| `--allow-insecure-ha`  | Accept plain `http://` to a peer that is not on loopback. The token and all replicated state, sealed secrets included, then cross the network in the clear. Only for a private network. |

`--role slave` works with HA: only the Raft leader follows the parent.

## Add, move or remove a replica

These admin routes work on any replica and take the admin token:

```sh
curl -H "Authorization: Bearer $TOKEN" https://ctl-1.internal:9901/admin/ha/members
curl -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"id":4,"addr":"https://ctl-4.internal:9901"}' https://ctl-1.internal:9901/admin/ha/members
curl -H "Authorization: Bearer $TOKEN" -X DELETE https://ctl-1.internal:9901/admin/ha/members/2
curl -H "Authorization: Bearer $TOKEN" -X PUT -H 'Content-Type: application/json' \
  -d '{"addr":"https://ctl-3.internal:8443"}' https://ctl-1.internal:9901/admin/ha/members/3
```

Start the new replica with `--ha-join` first. An add returns once it has caught up, which can
take minutes. Before an add or a move, the leader asks the address who it is and refuses (`422`)
if the id does not match, or if a new replica already has data. Removing the last voter is
refused. A joined replica keeps using `--ha-join` when it restarts.

Changing `--ha-peers` on an existing cluster does **not** move a replica. Use the `PUT`.

## From one controller to three

Restart the existing controller with `--ha-node-id` and the new `--ha-peers`, next to two empty
replicas. It keeps its data aside and the cluster imports it. Plugin installs are not carried
over: install them again. The details, including what happens when more than one replica has
old data, are in [Upgrading a single controller to HA](../../12-deployment.md#upgrading-a-single-controller-to-ha).

## Check that it works

`GET /admin/ha/members` shows the voters and the leader. Stop the leader: another takes over and
a config change still works.

## Related

[How controller HA works](../../deep-dive/topics/controller-ha.md), and the
[Controller API](../../reference/index.md).
