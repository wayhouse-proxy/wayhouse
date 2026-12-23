# Stored UI data

The web UI keeps a few records in the controller so every operator of a deployment sees the same thing: named **dashboards**, custom **themes**, saved fleet **filters**, an optional **form layout** override, and the deployment **defaults** (default dashboard and theme). The controller stores JSON and checks its shape, size and names; what a widget id or a token means is the UI's business, so an unknown widget id is kept (the UI shows a placeholder).

Under HA the records are written through Raft like plugin installs and readable on every replica. A standalone controller keeps them in its own database. Nothing here is a secret: do not put credentials in a dashboard, filter or layout.

## Roles

The controller checks only its bearer token. The UI backend (`/api/ui/*`) holds that token and applies the roles:

| Records                                | Read   | Write    |
| -------------------------------------- | ------ | -------- |
| dashboards, saved filters              | viewer | operator |
| themes, form layout override, defaults | viewer | admin    |
| operator node tags                     | viewer | operator |

## Controller API

| Route                                                              | What                                                                                                                                                                                                               |
| ------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `GET /ui/dashboards`, `/ui/themes`, `/ui/filters`                  | `{"items": [...]}`, each record with its `name`.                                                                                                                                                                   |
| `GET`/`PUT`/`DELETE /ui/dashboards/{name}`                         | One dashboard. The export shape is `{"name", "widgets": [{"id", "width", "settings"?}]}`.                                                                                                                          |
| `POST /ui/dashboards/{name}/rename`                                | `{"to": "new name", "revision"?: N}`: renames in one step and moves `defaults.dashboard` with it. `409` when `to` is taken or `revision` is stale. Answers `{"name"}`.                                             |
| `GET`/`PUT`/`DELETE /ui/themes/{name}`                             | One theme: `{"name", "base": "light"\|"dark", "tokens": {"bg": "#101216", ...}}`.                                                                                                                                  |
| `GET`/`PUT`/`DELETE /ui/filters/{name}`                            | One saved fleet filter (a JSON object).                                                                                                                                                                            |
| `GET /ui/node-tags`, `GET`/`PUT`/`DELETE /ui/node-tags/{instance}` | An operator's tags for one node: `{"name", "tags": {"rack": "r12"}}`, the rules of declared tags ([operations](06-operations-observability.md)). The UI backend serves them as `/api/fleet/nodes/{instance}/tags`. |
| `GET`/`PUT`/`DELETE /ui/layout`                                    | The form layout override. `404` means "use the shipped default".                                                                                                                                                   |
| `GET`/`PUT`/`DELETE /ui/defaults`                                  | `{"dashboard"?, "theme"?}`; `GET` answers an empty object when nothing is set, `DELETE` answers `404` then.                                                                                                        |

A dashboard carries a `revision`, which the controller counts up on every save (a dashboard saved before revisions reads as `0`). A `PUT` or rename that sends the `revision` it was edited from is refused with `409` and `"code": "stale"` when someone saved since; one without it (an import) overwrites. The answer to a `PUT` that sent a revision carries the next one.

A `PUT` replaces the record. The name in the path wins over a `name` in the body. Answers: `200` with the record, `204` on delete, `404` unknown record, `409` the collection is full, `422` malformed or over a limit (the text names the path, for example `widgets[0].width must be an integer from 1 to 12`).

## Limits

| Record       | Largest | Most records |
| ------------ | ------- | ------------ |
| dashboard    | 64 KiB  | 100          |
| theme        | 8 KiB   | 50           |
| saved filter | 4 KiB   | 200          |
| form layout  | 64 KiB  | 1            |
| defaults     | 1 KiB   | 1            |
| node tags    | 4 KiB   | 1000         |

Names are 1 to 64 characters without `/` or control characters, so a node whose instance id breaks that rule is listed but cannot be given operator tags (`422`). Tags are not removed when a node goes away. `POST /api/fleet/node-tags/prune` (operator role) lists the tagged nodes the aggregator does not list (`unlisted`); sent again with `{"names": [...]}` taken from that answer, it deletes those names that are still unlisted. It deletes nothing without names, because an aggregator that just restarted lists only the nodes that have pushed so far. `?dry_run=true` never deletes, any other value than `true` or `false` is a `400`, and an aggregator that lists no nodes at all answers `409`; or `DELETE /ui/node-tags/{instance}` one by one. Left alone they count against the 1000-record cap and travel with every list query. An empty `tags` object is refused (`422`): `DELETE` the record instead. A saved filter holds only the fleet filter fields: `q` (up to 200 characters), `state` (`ok`, `degraded` or `stale`), `region` (up to 64 characters) and `tags` (up to 16 strings of `key` or `key=value`, 128 characters each, a key may not be empty); any other key is a `422`. A dashboard holds at most 100 widgets, each `width` 1 to 12 (the grid has 12 columns). A theme may not be named `light`, `dark` or `system` (the built-ins); `defaults.theme` may be one of those or a saved theme. Deleting the dashboard or theme that is the default clears that default on every replica.

A theme is also held to the ten contrast checks of `docs/design-system/themes.md`. A theme that fails any answers `422` with `error` (the first failure in words, for example `ink on bg is 1.60:1, needs 4.5:1.`) and `failures`, a list of `{check, pair, value, needed, message}` for every failed check. The checks run on the node that takes the request (a follower refuses a failing theme itself, and the leader checks again before it proposes the write); replicas do not repeat them when they apply the entry. The Rust port in `ui_data/contrast.rs` and the web validator both pass the cases in `crates/wayhouse-ui/web/src/lib/theme/fixtures.json`.

## Form layout format (version 1)

The override is merged over the layout the UI ships. Paths are JSON Pointers into the config document.

```json
{
    "version": 1,
    "fields": {
        "/settings/admin/listen": {
            "group": "Admin",
            "order": 2,
            "widget": "text",
            "advanced": true,
            "page": "Global settings",
            "help": "Shown under the field."
        }
    }
}
```

Every key inside a field is optional; an unknown key or a wrong type is a `422` naming the path (`fields./settings/admin/listen.order must be an integer`). A path that matches no field is not an error: the UI ignores it with a warning, so a layout survives a schema change.

## Upgrading under HA

Like plugin installs, a write is refused until every replica runs a build that decodes UI data entries (`409` naming the node). Upgrade every controller before the first save. Reads are always served.

## Console sessions

With `wayhouse-ui --session-store controller` (from 0.6.0), browser sessions live in the controller, so every UI instance reads the same sessions and a sign-out or revoke is stored for all of them. Reads are served from the replica that takes the request, so a replica that is cut off from the cluster keeps answering with what it has until the session expires, and one that is behind may briefly not find a session that was just created. A record is named by the SHA-256 of the session id (never the id itself) and holds the role, the user name, the identity provider's subject, the times, and an opaque `data` string the UI seals itself. The routes are `PUT`, `GET` and `DELETE /ui/sessions/{hash}`, `POST /ui/sessions/{hash}/touch` and `DELETE /ui/sessions?username=`, which ends every session of one person (on the leader, one delete per session); the UI token may call them. `PUT` takes `?cap=N`: at N live sessions the expired ones go first, then the oldest of the lowest role, and a lower role never evicts a higher one (`409`). Replicas judge expiry by the clock of the controller that took the write. This is UI data level 11, so upgrade every controller before the first session is stored. While a replica is down, new sessions are refused (`409`, like every UI data write); touching and ending existing sessions still work.
