---
title: Regional health
description: Proxies that share a network path tell each other which backends are down.
sidebar:
    order: 4
---

Each proxy checks its backends itself (see [Pools and health checks](pools.md)). Regional
health lets the proxies that reach the backends over the same path, for example those in one
availability zone, pool their opinions: when enough of them see a backend as down, every one of
them stops using it.

The mesh can only take a backend **out**. A backend returns to a proxy only when that proxy's
own checks say it is healthy.

## Turn it on

Both keys go together; one without the other fails validation. They are read at startup only.

```yaml
settings:
    failure_domain: "eu-west-1a"
    gossip:
        bind: "10.0.1.4:7946"
        seeds: ["10.0.1.5:7946", "10.0.1.6:7946"]
        quorum_fraction: 0.66
        psk: { secret: gossip-psk }
```

| Key                               | Default | Meaning                                                                                                                                                                       |
| --------------------------------- | ------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `settings.failure_domain`         |         | A name for this group. It is a label: the proxies do not compare it, so **what makes a group is the shared `psk` and the `seeds`**.                                           |
| `settings.gossip.bind`            |         | Required. The UDP address this proxy listens and sends on. It is also the proxy's identity in the mesh, so it must be reachable: `0.0.0.0` is refused.                        |
| `settings.gossip.seeds`           | `[]`    | Addresses of other members to join through. Any live member is enough; the rest are discovered.                                                                               |
| `settings.gossip.quorum_fraction` | `0.66`  | Share of the members with an opinion on a backend that must say "down". Above `0.5`, at most `1.0`.                                                                           |
| `settings.gossip.psk`             |         | Required. Every datagram carries an HMAC with this key; others are dropped. A plain value needs at least 16 bytes; a `{ secret: name }` reference keeps it out of the config. |

Use one `psk` per group, and open the UDP port between its members only. The datagrams are
authenticated, not encrypted.

A build without the `gossip` cargo feature refuses a config that sets `settings.gossip`.

## Turn it off without a restart

The `gossip_verdicts` [feature flag](../operate/feature-flags.md) makes each proxy judge its
backends by its own checks again. The mesh keeps running.

## Mixed versions

The mesh has its own wire version. Proxies on incompatible releases do not exchange health
during a rolling upgrade; each keeps its own checks.

## Check that it works

`curl -s localhost:9900/metrics | grep -E 'wayhouse_(gossip|backend_domain_down)'`

| Metric                                    | What to look for                                                                         |
| ----------------------------------------- | ---------------------------------------------------------------------------------------- |
| `wayhouse_gossip_members`                 | The number of members this proxy knows.                                                  |
| `wayhouse_gossip_messages_total`          | Rises in both directions (`direction`).                                                  |
| `wayhouse_gossip_auth_rejected_total`     | A wrong `psk` somewhere.                                                                 |
| `wayhouse_gossip_stale_rejected_total`    | A replay, or a member whose clock is more than 30 s off. Run NTP.                        |
| `wayhouse_gossip_version_rejected_total`  | A member on an incompatible release.                                                     |
| `wayhouse_gossip_registers_dropped_total` | `reason="future"`: a member's clock runs more than 60 s ahead, so its votes are ignored. |
| `wayhouse_backend_domain_down`            | `1` while the group's verdict holds a backend down.                                      |

## Related

[How the mesh works](../../deep-dive/topics/gossip-health.md).
