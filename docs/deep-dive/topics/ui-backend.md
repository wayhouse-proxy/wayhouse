---
title: "The UI backend: sessions, auth and proxying"
description: Why the operator console has a backend of its own that holds every machine token, how its sessions, roles and login limits work, which browser attacks it defends against, and how it relays the controller and the aggregator without becoming a third authority.
---

The operator console runs in a browser, and a browser is the most exposed place in the fleet. It runs other people's pages in the same process, it keeps credentials in memory and storage, and anyone who can make an operator open a link has a foothold. The console therefore never talks to the controller or the aggregator itself. It talks to **`wayhouse-ui`**, a small server whose only job is to be the browser's one trusted peer. This page explains how it is built. The options are in the [Manual](../../manual/index.md) and the generated [Reference](../../reference/index.md). The browser side is in [the UI frontend](ui-frontend.md).

## The problem

1. **A browser must not hold fleet credentials.** A token in a browser is a token in every script that page ever loads.
2. **Two services, one console.** Reads and operational verbs live in the aggregator, config in the controller, each with its own token.
3. **More than one operator.** Different people should be able to read, operate or change the fleet, and an action should be attributable.
4. **The login is an attack surface.** Password checking is expensive on purpose, so unlimited attempts are both a guessing target and a cheap way to burn CPU.
5. **A browser can be steered by another site.** A page the operator happens to visit can try to call a local server.
6. **Updates must be live,** without every browser tab holding its own connection to the aggregator.

## A backend for the frontend

`wayhouse-ui` is a **dedicated process**, not part of the controller or the aggregator. It holds both services' machine bearer tokens itself, and calls each on the operator's behalf. **The browser never holds a bearer token for anything.** It holds only a session cookie for `wayhouse-ui`.

It is also **not a third authority**. It has no store and no fleet data of its own, and it decides nothing beyond "is this a valid session, and is the role high enough". Nothing in it outlives a restart except the fact that sessions are gone, the same ephemeral posture as [the aggregator](aggregator.md). It is one process on one port: the API, the WebSocket and the built frontend all come from it.

## Sessions

A login creates a session in an in memory store. The session id is 32 random bytes, 256 bits, hex encoded. Its length is chosen to resist being _guessed_, which matters here more than for the fleet's other bearer tokens, because those are operator chosen secrets and this one is generated and only has to be unguessable, not memorable. Sessions have **both an idle and an absolute timeout**, and the store is **capped**, so a stolen cookie has a bounded life and `POST /ui/login` cannot grow the map without limit. A restart logs everyone out, and nothing durable is lost.

The cookie is `SameSite=Lax`, which is one of the defences described below.

## Roles

There are three roles, declared from low to high so that "at least this role" is a comparison:

- **viewer**: every read.
- **operator**: plus the intent verbs that the aggregator fans out (backends, route hints, drain).
- **admin**: plus config submit, rollback and promote, adoption, and the records and settings that change the fleet.

The design is explicit that this is not a general permission matrix. Every route the process serves already falls into one of these three buckets, and a richer model would solve a problem this surface does not have. A gate takes a minimum role. A missing or invalid session is a **401** and a valid session with too low a role is a **403**, so the frontend can tell "not logged in" from "logged in, not allowed". On success, the username is placed in the request as the **actor**, and the proxies forward it as `X-Actor`, which the controller records per revision. That is the durable half of the audit trail.

Accounts come from a users file with Argon2id password hashes and a role each. `--hash-password` produces a hash so plaintext never sits in a file. The older single shared `--ui-password` is kept as a legacy mode that is implicitly admin, which the module notes as the one place the project's usual "clean break over compatibility shim" stance did not apply. Open mode, with no password and no users file, is loopback only by policy.

## Login limits

Every login attempt in users file mode costs an Argon2 verification, so an unthrottled login is a brute force target and a cheap CPU attack at once. Three limits apply to each attempt:

- **A token bucket per client address**, an IPv6 address by its `/64`.
- **A growing delay per username and client address.** Each attempt by a client at a name pushes that client's next admission out, 100 ms after the first and doubling up to a 5 second cap. A successful login clears the client's delay. The delay is per _client_, not per account, on purpose: a delay shared by every client would let one tight loop hold a known name locked forever.
- **A looser token bucket per username across all clients,** so a botnet cannot spread its guesses over one account.

Names hash into a **fixed set of 1,024 slots**, real or not, so the limits reveal nothing about which accounts exist and the memory is bounded. The known limits are written in the module. Behind a reverse proxy every client shares the proxy's address, so the per client delay degrades to a per name delay and the per address bucket to a global one, though the per name ceiling still holds. A botnet that out runs the per name ceiling can still crowd the owner out for as long as it keeps it up. The state is per replica and in memory.

## Cross site defences

Open mode is loopback only, and loopback is exactly where the operator's own browser is the attacker's vehicle: any page the operator visits can `fetch("http://127.0.0.1:…/api/config/rollback/1", {method: "POST"})`, and a plain text "simple request" needs no preflight. So everything the process serves besides the static frontend passes an **origin guard**, in authenticated mode as well, where it costs nothing and also covers the WebSocket upgrade:

- For an unsafe method (anything but `GET`, `HEAD` and `OPTIONS`) or a WebSocket upgrade: when the browser sends `Sec-Fetch-Site`, it must be `same-origin` or `none`, which is a URL the user typed. `cross-site` and `same-site` are refused.
- When `Sec-Fetch-Site` is absent, a present `Origin` must name the host the request was addressed to, and `null` is refused. When `Sec-Fetch-Site` already says same origin, the browser has decided, so a `Host` rewritten by a reverse proxy cannot turn a legitimate request into a 403.
- A request with neither header, such as `curl`, a script or the end to end tests, is not a browser driven cross site request and passes.
- In open mode, **every request's `Host` must also be a loopback name or address**, which defeats DNS rebinding of an attacker's own name to 127.0.0.1.

## Single sign-on

An OpenID Connect sign-in ends in the same kind of session as a password login: the callback verifies the ID token, maps the groups claim to a role through the provider's own map, and mints a new random session id. Nothing else in the process knows a session came from SSO, apart from a `sso:` prefix on the audit name. The manual's [single sign-on page](../../manual/security/single-sign-on.md) says how to run it; this section is the threat register behind it and the test that answers each line. The tests are in `crates/wayhouse-ui/tests/oidc_login.rs` unless a unit module is named.

The login attempt is one sealed cookie (AES-256-GCM, bound to the cookie name), so no server state lives between the redirect out and the callback and any instance with the key can finish it. The state, nonce and PKCE verifier are in it and it is deleted on use. Sessions are local to one instance, or in the controller with `--session-store controller`, where only a hash of the id is stored.

| Threat                                                      | Defence                                                                                                                          | Test                                                                                                                                                                                            |
| ----------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| T1 forged callback (login CSRF)                             | state in the sealed cookie, single use                                                                                           | `a_forged_or_missing_state_is_refused`, `a_callback_without_the_login_cookie_is_refused`                                                                                                        |
| T2 token replay and mix-up                                  | nonce, exact `iss`, `aud` and `azp`, code used once                                                                              | `bad_tokens_are_refused`, `a_token_for_another_authorized_party_is_refused`, `a_replayed_code_is_refused`                                                                                       |
| T3 algorithm confusion                                      | RS256, ES256 and EdDSA only; the key's own `alg`                                                                                 | `algorithm_confusion_is_refused`                                                                                                                                                                |
| T4 key set poisoning, unknown `kid` floods, provider outage | https, refetch limits, last good set kept                                                                                        | `a_rotated_signing_key_is_picked_up_once_and_a_flood_does_not_refetch`, `a_token_signed_by_an_unknown_key_is_refused`, `login_while_the_provider_is_down_is_503_and_password_login_still_works` |
| T5 SSRF through provider metadata                           | every fetched URL is checked, no redirects, size and time caps                                                                   | `a_private_issuer_is_refused_without_connecting`, `endpoints_in_the_discovery_document_are_checked_too`, `an_oversize_provider_answer_is_cut_off`                                               |
| T6 open redirect via `return_to`                            | same-site paths only                                                                                                             | `return_to_cannot_leave_the_site`                                                                                                                                                               |
| T7 claim confusion                                          | exact, case-sensitive match; strings in an array or one space-separated string; default deny                                     | `group_names_match_exactly_and_case_sensitively`, `odd_group_claims_give_no_role`, `no_mapped_group_means_no_login`                                                                             |
| T8 stale privilege after a group change                     | role is fixed per sign-in, SSO sessions end after `--oidc-session-max-age-secs`                                                  | documented limit                                                                                                                                                                                |
| T9 name collision with a local user                         | `sso:` prefix, keyed on `iss` and `sub`                                                                                          | `display_names_are_prefixed_and_header_safe` (unit), `each_provider_has_its_own_button_and_audit_prefix`                                                                                        |
| T10 session fixation                                        | a new random id every login; the login cookie never becomes the session                                                          | `the_sso_session_is_a_new_id_each_time_and_never_the_login_cookie`                                                                                                                              |
| T11 forged or replayed login cookie                         | AEAD, ten minute expiry, key rotation                                                                                            | `a_tampered_cookie_or_one_sealed_with_another_key_is_refused`, `a_rotated_key_list_still_opens_the_old_cookie`, `an_expired_login_cookie_does_not_open` (unit)                                  |
| T12 cookie flags lost behind a proxy                        | https public URL required except on localhost                                                                                    | `startup_rules` (unit)                                                                                                                                                                          |
| T13 callback brute force and token endpoint load            | per address bucket and a ceiling of 60 exchanges a minute                                                                        | `the_callback_is_throttled_per_address`, `the_exchange_ceiling_holds_across_clients`                                                                                                            |
| T14 provider down locks everyone out                        | local login stays unless `--oidc-only`                                                                                           | `with_sso_as_the_only_login_the_password_route_is_off_and_nothing_is_open`, `startup_rules` (unit)                                                                                              |
| T15 secrets in logs, URLs or pages                          | secret from a file, generic error page, tokens never logged                                                                      | `no_secret_token_or_code_reaches_the_log_or_a_page`                                                                                                                                             |
| T16 callback or session on another instance                 | sealed login state; controller session store                                                                                     | `a_second_instance_with_the_same_key_completes_the_login`, `a_shared_sso_session_works_on_another_replica_and_ends_on_logout`                                                                   |
| T17 vulnerable dependencies                                 | `cargo audit` and the accepted-advisory list                                                                                     | CI                                                                                                                                                                                              |
| T18 clock skew                                              | small capped skew, one log line                                                                                                  | `a_little_clock_skew_is_tolerated`                                                                                                                                                              |
| T19 stolen UI token poisons the session store               | hashed ids; the UI token already is the console's authority                                                                      | documented limit                                                                                                                                                                                |
| T20 write amplification from login spam                     | per address bucket and the ceiling in front of the store                                                                         | `the_exchange_ceiling_holds_across_clients`                                                                                                                                                     |
| T21 stale cache after a revoke                              | 30 second cache, pending sign-out list                                                                                           | unit tests in `session_shared.rs`                                                                                                                                                               |
| T22 open redirect through sign-out                          | the address comes from the provider's metadata and this console's public URL, never the request; an unusable endpoint is ignored | `logout_sends_the_browser_to_the_providers_end_session_endpoint`, `a_private_end_session_endpoint_is_ignored_not_fatal`                                                                         |
| T23 UserInfo for another subject                            | the `sub` must match                                                                                                             | `a_userinfo_answer_for_another_subject_is_refused_even_when_groups_were_in_the_token`                                                                                                           |
| T24 email match on an unverified address                    | `email_verified` required; `iss` plus `sub` recommended                                                                          | `an_email_entry_needs_a_verified_email_in_the_token`                                                                                                                                            |
| T25 mix-up between providers                                | the provider is in the sealed cookie; `iss` in the callback is checked                                                           | `a_login_started_at_one_provider_is_refused_at_another`, `a_callback_naming_another_issuer_is_refused`                                                                                          |
| T26 one compromised provider                                | each provider has its own map                                                                                                    | `roles_come_from_each_providers_own_map`                                                                                                                                                        |

## Relaying, thinly

The proxies to the aggregator and to the controller are **thin and stateless**. The browser's cookie never becomes a bearer token. The aggregator proxy relays fleet reads at viewer and the intent verbs at operator. The controller proxy relays config reads at viewer, and writes (submit, rollback, promote, release of a tunnel address, confirm and revert of a trial) at admin. A config submit's body is raw YAML text, so it is forwarded byte for byte with no content type forced on it, and the base revision guard and its 409 pass through untouched.

Details that matter:

- **Upstream headers are forwarded faithfully**, minus the hop by hop ones whose framing describes only that hop, so a caller sees the revision header exactly as the controller sent it.
- **A name in a path is re encoded** so it stays a single path segment, and the dot segments that a URL normaliser would resolve away from the intended route are refused.
- **The stored records,** dashboards, themes and filters, are relayed to the controller with viewers reading, operators writing dashboards and filters, and admins writing themes, the layout override and the defaults (see [stored UI data](ui-data.md)).
- **Process flags** of the fleet's own programs are read and written through settings files. The programs notice a change, restart, and **undo it unless it is confirmed**. Applying, confirming and undoing need admin. Credentials never pass through, since the settings crate refuses token, password and PSK flags.
- **Web sync** status is a read of a sidecar's metrics, showing the few numbers an operator wants.

## Live updates through one subscription

The console shows the fleet changing. Rather than one aggregator connection per browser tab, the backend keeps **one shared subscription** to the aggregator's event stream, holds the most recent view as raw text it never interprets, and **fans it out to every connected browser** over a WebSocket. The subscription reconnects with backoff from 500 ms to 30 seconds. The socket is behind the same session check as everything else, since an upgrade request is an ordinary `GET` until the handshake completes. A socket is closed with the policy violation code, 1008, when its session ends, sockets are capped at 256 by default, a message from the browser is limited to 4,096 bytes, and a slow reader is dropped after a 10 second send timeout.

## Serving the frontend

The built frontend is served as a fallback beneath every route the API does not claim, so one port is all an operator's browser talks to. A page path that no file matches gets the app, so a reload or a pasted link on a client route works. Two rules prevent confusing failures. Unknown paths below the prefixes the backend owns are **errors, never the app**. And a path that names a file, with an extension in its last segment, is a file or a 404, so a stale hashed asset after an upgrade is not answered with the app as `text/html` and status 200. Hashed build output may be cached for good, since its name changes with its content. The module notes the cost: a client route containing a dot would 404.

## What was traded away

- **Sessions do not survive a restart.** Everyone logs in again.
- **A coarse role model.** Three roles, no per route permissions.
- **Login limits are per replica,** and a reverse proxy collapses the per client signals.
- **One more process to run,** in exchange for keeping every machine token out of the browser.
- **Relaying costs a hop** and means a feature must be added to the proxy before the console can use it.

## Where to look

- `crates/wayhouse-ui/src/session.rs`, `auth.rs`, `role.rs` and `users.rs`: sessions, gates, roles and accounts.
- `crates/wayhouse-ui/src/login_limit.rs` and `origin_guard.rs`: login throttling and the cross site checks.
- `crates/wayhouse-ui/src/aggregator_proxy.rs`, `controller_proxy.rs`, `ui_data_proxy.rs` and `proxy_util.rs`: the relays.
- `crates/wayhouse-ui/src/fleet_feed.rs` and `ws.rs`: the shared subscription and the WebSocket.
- `crates/wayhouse-ui/src/process_api.rs` and `web_sync_api.rs`: process flags and web sync status.
- `crates/wayhouse-ui/src/static_files.rs`: serving the frontend.
