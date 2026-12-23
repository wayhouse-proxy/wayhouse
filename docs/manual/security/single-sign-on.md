---
title: Single sign-on for the console
description: Sign in to the admin console with an OpenID Connect identity provider, map its groups to roles, and keep a password login as the way back in.
sidebar:
    order: 4
---

The console can sign people in through your identity provider (Keycloak, Authentik, Entra or any other OpenID Connect provider that puts groups in the token; Google needs a broker) instead of, or next to, a local password. A signed-in user gets the same session as a password login, so roles, audit names and everything behind them work as before. Single sign-on only covers the browser console. Machine tokens for the API and the CLI are not affected.

Settings for Keycloak, Authentik, Entra and Google, and what to do when sign-in breaks, are on [the provider recipes and runbook page](single-sign-on-providers.md).

## What happens at sign-in

1. The login page shows **Sign in with SSO** when `--oidc-issuer` is set (one button per provider with `--oidc-providers-file`).
2. The browser goes to your provider (authorization code flow with PKCE, a `state` and a `nonce`). The attempt is kept in a short-lived sealed cookie in the browser, so the server stores nothing and any UI instance can finish the login.
3. The provider sends the browser back to `<public-url>/ui/oidc/callback`. The console checks the `state`, trades the code for an ID token and verifies it: signature (RS256, ES256 or EdDSA only), issuer, audience, expiry and nonce. A token signed with a shared secret (HS256) or with no signature is refused.
4. The user's groups decide the role. The highest matching role wins. A user in none of the mapped groups is **refused**, not made a viewer.
5. The console sets its usual session cookie. The audit name is `sso:<name>`, so an SSO user `alice` never looks like a local user `alice`.

Every failure shows one generic page with a short code (a callback with a malformed query is a plain `400`). The reason is only in the console's log.

## Set it up

Register the console at your provider as a confidential web client with the redirect URI `https://<console-host>/ui/oidc/callback`, then start the UI with:

```sh
wayhouse-ui \
  --oidc-issuer https://auth.example.com/realms/ops \
  --oidc-client-id wayhouse-ui \
  --oidc-client-secret-file /etc/wayhouse/oidc-client-secret \
  --oidc-public-url https://console.example.com \
  --oidc-role-map admin=wayhouse-admins,operator=wayhouse-ops,viewer=wayhouse-viewers \
  --users-file /etc/wayhouse/users.yaml
```

The provider must put the user's groups into the ID token (a `groups` claim by default). Prefer stable group ids over display names that can be renamed.

| Flag                             | What it does                                                                                                                                                                         |
| -------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `--oidc-issuer`                  | The provider's issuer URL. Must be https. Turns single sign-on on. The console finds the rest through `/.well-known/openid-configuration`.                                           |
| `--oidc-providers-file`          | Several providers instead of `--oidc-issuer`: a YAML file, see "Several identity providers" below. Use one or the other.                                                             |
| `--oidc-client-id`               | The client id registered at the provider.                                                                                                                                            |
| `--oidc-client-secret-file`      | File holding the client secret (or `$CREDENTIALS_DIRECTORY/oidc-client-secret`). There is no value flag. Omit it for a public client that uses PKCE only, if the provider allows it. |
| `--oidc-public-url`              | How browsers reach the console. Must be https, except for `localhost`. The redirect URI is this plus `/ui/oidc/callback`.                                                            |
| `--oidc-role-map`                | `role=group` entries, comma separated. Roles are `admin`, `operator` and `viewer`; several groups may map to one role. Matching is exact and case sensitive. Required.               |
| `--oidc-groups-claim`            | The ID token claim that lists the groups (an array of strings or one space separated string). Default `groups`.                                                                      |
| `--oidc-display-claim`           | The claim shown as the user's name. Default `preferred_username`; a verified `email`, then the subject, are the fallbacks.                                                           |
| `--oidc-scopes`                  | Scopes to ask for besides `openid`, comma separated. Default `profile,email`. Add what your provider needs to release the groups claim.                                              |
| `--oidc-session-max-age-secs`    | How long an SSO session lasts at most. Default 28800 (8 hours), never longer than `--session-max-age-secs`. Roles are read at sign-in, so a removed group takes effect by then.      |
| `--oidc-clock-skew-secs`         | Clock difference to the provider that is tolerated. Default 60, at most 300.                                                                                                         |
| `--oidc-state-key-file`          | File with 32 or more random bytes that seals the sign-in cookie. Give every UI instance the same file. Repeat the flag while rotating: the first file seals, all of them open.       |
| `--oidc-allow-file`              | YAML allow-list. With it, a user must be listed **and** be in a mapped group. Re-read on `SIGHUP`; a file that no longer parses keeps the old list. See below.                       |
| `--oidc-only`                    | Run with single sign-on as the only login. See below.                                                                                                                                |
| `--oidc-allow-insecure-loopback` | Accept an `http://` issuer on a loopback address, and then only loopback addresses for every request to the provider. For trying it out on one machine; never for production.        |

Without `--oidc-state-key-file` the console uses a random key per process. That is fine for one UI instance; with several, a login started on one cannot be finished on another.

## Several identity providers

To offer more than one provider (a company directory and a partner's, say), list them in a YAML file and pass it as `--oidc-providers-file` instead of `--oidc-issuer`:

```yaml
providers:
    - name: corp # a-z, 0-9 and '-', up to 32 characters
      issuer: https://auth.example.com/realms/ops
      client_id: wayhouse-ui
      client_secret_file: /etc/wayhouse/corp-oidc-secret # omit for a public client
      role_map: [admin=wayhouse-admins, viewer=wayhouse-viewers]
      scopes: [profile, email, groups] # optional, default profile and email
      groups_claim: groups # optional
      display_claim: preferred_username # optional
      allow_file: /etc/wayhouse/corp-allow.yaml # optional
    - name: partner
      issuer: https://login.partner.example
      client_id: wayhouse
      role_map: [viewer=guests]
```

`--oidc-public-url`, `--oidc-state-key-file`, `--oidc-session-max-age-secs`, `--oidc-clock-skew-secs` and `--oidc-only` stay flags and apply to all of them. The client, role map and allow-file are set per provider, and a client secret is only ever read from its own file, so one provider never sees another's. The flags `--oidc-client-id`, `--oidc-client-secret-file`, `--oidc-role-map` and `--oidc-allow-file`, and a non-default `--oidc-scopes`, `--oidc-groups-claim` or `--oidc-display-claim`, are refused next to the file: set them per provider in it.

- The login page shows one button per provider, and each provider has its own redirect URI to register: `https://<console-host>/ui/oidc/<name>/callback`. Register exactly that address for each provider, with no wildcard; a provider that accepts patterns would let another path receive the code.
- The user's audit name is `sso:<name>:<user>`, so equal user names at two providers never collide in the audit log. The identity is the provider plus the subject.
- The sign-in cookie records which provider the login started at. A callback that arrives at another provider is refused and no code is sent anywhere, so a code or token from one provider can never be redeemed at another (the OAuth "mix-up" attack).
- Each provider has its own discovery, key set and role map. One provider being down does not affect the others.
- Every configured provider is trusted to say who is an admin if its own role map allows it. Map only the groups you mean to, and give a less trusted provider no `admin` entry at all.
- `SIGHUP` re-reads every provider's allow-file.
- An allow-file belongs to one provider. Give each provider its own, or use `iss` plus `sub` entries, which name the provider's issuer and so can never match a person at another one.

## Only let listed people in

By default everyone the provider vouches for who is in a mapped group may sign in. To also require a name on a list, pass `--oidc-allow-file`:

```yaml
users:
    - { iss: https://auth.example.com/realms/ops, sub: 7f3c2a, role: viewer }
    - { email: ops@example.com }
```

An entry is either `iss` plus `sub` (the safe key: it never changes for a person) or `email`, which only matches when the token says `email_verified: true`, because an address can be reassigned. The optional `role` can only lower the role the groups give, never raise it. Remove a line and send `SIGHUP` to the UI to lock a person out for new sign-ins; sessions that already exist keep running until you [end them](#remove-a-persons-access-now) or they expire. The allow-file only applies to single sign-on; password logins (`--users-file`, `--ui-password-file`) are not checked against it. If several entries match one person, the lowest role wins.

## Groups at the UserInfo endpoint

Some providers keep the groups (or the display name) out of the ID token and serve them at the UserInfo endpoint. When the provider advertises `userinfo_endpoint` and the token lacks the groups claim or the display claim, the console asks UserInfo once, with the access token, during sign-in. The rules:

- The answer's `sub` must equal the ID token's `sub`. A different subject is a hard refusal (`401`), even if the token already had the groups.
- Only claims the ID token lacks are taken over, and the token's own claims always win. `email` and `email_verified` come over only together, and only when the token has neither.
- If the groups are missing from the token and UserInfo fails, answers something other than plain JSON (a signed JWT answer is not supported), or has no groups either, the sign-in is refused (`503`, or `403` when there is simply no mapped group). If only the display name was missing, a failing UserInfo costs nothing: the login goes through with the email or subject as the name.
- The same URL rules and size and time limits apply as for the other provider calls. The access token is dropped when the callback ends and nothing from UserInfo is kept.

## Remove a person's access now

Removing someone from a group or the allow-file only stops new sign-ins. A session that is already open keeps its role until it expires (8 hours by default). To cut them off:

1. Remove them from the group or the allow-file (and `SIGHUP` the UI), so they cannot sign in again. For a password account, edit the users file and restart every UI instance: the file is only read at start, password sessions stay on the instance that issued them, and the restart ends those, so you are done.
2. As an admin, end their SSO sessions. Sessions are matched by the audit name, `sso:alice`, or `sso:corp:alice` with several providers. That is a display name and it can change at the provider, so search the log for `SSO sign-in` lines with the person's `subject` and end every name you find. In the browser console of a signed-in admin:

    ```js
    await (await fetch("/ui/sessions?username=sso:alice", { method: "DELETE" })).json();
    ```

    The answer is `{"ended": 2}`, the number of sessions ended. From a script, send the same `DELETE` with the session cookie of a password login.

With `--session-store controller` this covers the SSO sessions of every UI instance, and takes effect within about 30 seconds on all of them, the one you called included. With the default store it covers only the instance that got the request, so call each instance directly, or restart them all. A `502` means the controller could not end the shared sessions: try again.

## Keep a way back in

A break-glass login over plain http can fail in a browser that still holds the `Secure` session cookie of an earlier single sign-on: the browser does not let a plain-http page replace it. Use https, a private window or another host name for the console.

If the provider is down or the group map is wrong, nobody could sign in. So the console refuses to start with single sign-on and **no** local login unless you pass `--oidc-only`. Keep `--users-file` or `--ui-password-file` as the break-glass login: it stays on the login page next to the SSO button, and every use is logged at warning level. With `--oidc-only` and no users file or password file, the password route is switched off; to recover, restart the UI with a users file. If you do keep a users file or password with `--oidc-only`, password login stays available.

The first request after start asks the provider for its configuration. The console starts either way. Until the provider answers, **Sign in with SSO** answers `503` and password login keeps working. The provider's signing keys are fetched again every hour, and once when a token names a key the console does not know (at most every five minutes), so a key rotation at the provider needs no restart.

## Run several UI instances

By default an SSO session lives in the memory of the UI instance that signed you in, so a restart signs everyone out and a request that lands on another instance asks you to sign in again. With `--session-store controller` (needs `--controller-url` and `--oidc-issuer`) SSO sessions are kept in the controller instead, so every instance accepts the cookie and a restart signs nobody out. Only a hash of the session id is stored; the cookie value never leaves the instance that received it.

- A session is trusted for 30 seconds after the controller last confirmed it. A sign-out or revoke done on one instance therefore reaches the others within about 30 seconds; on the instance that handled it, it is immediate. A session revoked just before the controller goes down stays readable (as a viewer) on the other instances for up to about five and a half minutes.
- A sign-out the controller did not receive (it was down) is refused on that instance at once, stays refused for a minute after the controller confirms it, and is retried in the background until it is delivered or the session would have expired anyway. The retry list is in memory, and it keeps at most 1,000 sign-outs for cookies this instance could not check against the controller (the oldest goes first), so a flood of made-up cookies during an outage cannot push a real sign-out out; so restarting that instance before the controller is back loses it; the session then lives on until its normal expiry.
- The time of last use is written back to the controller at most every five minutes. An instance that did not see the activity reads an older time, so it may end an idle session up to five minutes _early_, never late.
- If the controller cannot be reached, a session it confirmed in the last five and a half minutes keeps working **read-only** (as a viewer). Older sessions are refused.
- New SSO sign-ins need every controller node to be up and on a current build: with one node down they answer `503`, and the log says the session store is unavailable. So with `--oidc-only` too, one controller down means nobody can sign in (the UI warns at start): keep a users file or password as the way back in. They also answer `503` when the store is full of sessions with a higher role than the new one.
- Right after sign-in a request that lands on another instance can be told to sign in again, if that instance's controller node has not caught up yet; a reload fixes it.
- `--max-sessions` also caps the controller's store: at the cap the oldest session of the lowest role goes first.
- Password and users-file logins stay in the instance that issued them, so the break-glass login works with the controller down. To end every session of one person, see [above](#remove-a-persons-access-now).

## Limits to know about

- **The provider must have a public address.** The console refuses to call private, loopback and link-local addresses, so that nobody can use it to reach internal services. A self-hosted Keycloak or Authentik at an address like `10.0.0.5`, or at a name that resolves to one, makes **Sign in with SSO** answer `503` (`idp-unavailable` in the log). Only `--oidc-allow-insecure-loopback`, for trying it out on one machine, allows a loopback address; nothing allows a private one.
- All users together can finish 60 SSO logins a minute. Someone sending bad callbacks from several addresses can use that up and block SSO logins while they keep sending; password login still works.
- Some providers send the groups as one text separated by spaces, which the console splits. A group named `ex members of wayhouse-admins` would then count as `wayhouse-admins`. Use a provider setting that sends a list, or allow no spaces in group names.
- Signing out ends the provider's own session too, when the provider publishes an `end_session_endpoint` (OIDC RP-initiated logout). The browser is sent there with `client_id`, the ID token from sign-in as `id_token_hint`, and a return address of `<public-url>/`: register that address as an allowed post-logout redirect at the provider. The ID token is kept sealed in the session record and appears in the clear only in that one redirect address, so the browser (and the provider's access log) sees it at sign-out; it is never logged here. A token over 4 KiB is not kept as a hint (only `client_id` is sent). Opening it needs the sign-in key: with `--session-store controller`, give every UI instance the same `--oidc-state-key-file`, or sign-out at the provider only works where the user signed in (the UI warns at start). A provider with no such endpoint, or one that is not https and public (it is ignored with a warning), gets console sign-out only, and **Sign in with SSO** may then log you straight back in. Password logins never leave the console on sign-out.
- Without `--session-store controller`, sessions are held in the memory of one UI instance: a request that lands on another instance is not signed in (the browser signs in again through the provider, which is usually silent) and a restart signs everyone out.
- A provider that leaves groups out of the token for users with very many groups (Entra "overage") gives those users no role, so they are refused. Entra's UserInfo endpoint does not return groups either; its overage answer points to the Graph API, which the console does not call.
- Every configured provider is trusted to say who is an admin if the role map allows it.
