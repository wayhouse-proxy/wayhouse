---
title: "Single sign-on: provider recipes and runbook"
description: What to set at Keycloak, Authentik, Entra and Google for console sign-in, and what to do when the provider is down or someone cannot sign in.
sidebar:
    order: 5
---

This page shows what to set at four common providers so [single sign-on](single-sign-on.md) works, and what to do when sign-in breaks. The flags are explained on the main page; here are only the provider-side settings.

> [!NOTE]
> Menu names at the providers change from release to release. Treat the names below as a guide and check your provider's own documentation for the current wording. What the console needs never changes: an https issuer, a confidential client, one exact redirect address, and a claim that lists the user's groups.

## What every provider needs

- A **confidential web client** (with a client secret) using the authorization code flow.
- The redirect address `https://<console-host>/ui/oidc/callback`, or `https://<console-host>/ui/oidc/<name>/callback` for a named provider. Register exactly that address; no wildcards.
- Optional, for sign-out at the provider: `https://<console-host>/` as an allowed post-logout redirect.
- A **groups claim** in the ID token (or at the UserInfo endpoint) that holds the names the role map uses. Without it nobody gets a role and every sign-in is refused.

Then start the UI with the issuer, the client id, a secret file, the public URL and a role map:

```sh
wayhouse-ui \
  --oidc-issuer https://idp.example.com/realms/ops \
  --oidc-client-id wayhouse-console \
  --oidc-client-secret-file /etc/wayhouse/oidc-secret \
  --oidc-public-url https://console.example.com \
  --oidc-role-map admin=wayhouse-admins,operator=wayhouse-ops,viewer=wayhouse-viewers \
  --oidc-state-key-file /etc/wayhouse/oidc-state-key
```

Check the issuer before you start: open `<issuer>/.well-known/openid-configuration` in a browser. Its `issuer` field must equal `--oidc-issuer` character for character, or every token is refused.

## Keycloak

- Issuer: `https://<host>/realms/<realm>`.
- Create a client with client authentication on and the standard flow only. Add the redirect address, and the post-logout redirect if you want sign-out at Keycloak.
- Groups are not in the token by default. In the client's dedicated scope add a **Group Membership** mapper with the token claim name `groups` and "Add to ID token" on. With "Full group path" on, the values look like `/wayhouse-admins`, and the role map must say the same.

## Authentik

- Issuer: `https://<host>/application/o/<application-slug>/` (the trailing slash is part of it).
- Create an OAuth2/OpenID provider and an application, set the client type to confidential, and add the redirect address as a strict match.
- **Select an RSA signing key** in the provider's settings (the self-signed certificate Authentik ships is fine). Without one Authentik signs ID tokens with HS256, which the console refuses on purpose, and some versions then publish a key list the console cannot read. The symptom is `503` or `401` on every sign-in even though Authentik itself is up.
- Authentik's default `profile` scope carries a `groups` claim. Keep `profile` in `--oidc-scopes` (it is by default) and put the people in groups named like the role map says.

## Microsoft Entra ID

- Issuer: `https://login.microsoftonline.com/<tenant-id>/v2.0`.
- Register a web application, add the redirect address, and create a client secret. Secrets expire: note the date, and replace the file before it.
- In Token configuration, add a **groups claim**. Entra sends group **object ids** (GUIDs), so the role map names them: `admin=11111111-2222-3333-4444-555555555555`. Group names are not what arrives.
- A user in too many groups (over about 200 in a token) gets no groups claim, only a pointer to the Graph API, and the console does not follow it. That user is refused. Limiting the claim to groups assigned to the application keeps tokens small, but then **nested groups are not included**: people must be direct members of an assigned group, or they get `403`.

## Google

Google's ID tokens carry no groups claim, and its UserInfo endpoint has none either. The console therefore cannot give a Google user a role: every sign-in is refused as "no mapped group". Use Google only behind an identity broker that adds groups (Keycloak or Authentik can broker Google), and point the console at the broker.

## When the provider is down

Nothing here needs an emergency change: the console keeps running, and sessions that already exist keep working. What new sign-ins do depends on whether the console has already talked to the provider since it started.

1. **Sign in with the break-glass login.** The password or `--users-file` login stays on the login page next to **Sign in with SSO**. Every use is logged at warning level. If the console was started with `--oidc-only` and no local login, restart it with a users file.
2. **A console that has not reached the provider yet** (it started while the provider was down): **Sign in with SSO** answers `503`, and the console asks again at most every ten seconds, so it recovers by itself.
3. **A console that already has the provider's settings** keeps using them for up to 24 hours. **Sign in with SSO** still sends people to the provider, which is down, so they see the provider's or the browser's error. If they somehow come back with a code, the exchange fails and they see `401`. A failed refresh is not tried again for five minutes. Tokens from a provider that is only slow still verify against the cached keys. After 24 hours without a successful refresh the console treats the provider as unavailable (`503`) and asks it again every ten seconds, so it recovers soon after the provider is back.
4. **Check the console's log** for `OIDC discovery failed` (the line names the provider) and `SSO sign-in refused` (with a short reason code, never a token).
5. **Several providers:** a provider that is down affects only its own button.
6. **Afterwards:** nothing to clean up. If you changed the role map or the allow-file meanwhile, `SIGHUP` re-reads the allow-file; a changed role map needs a restart.

## When someone cannot sign in

| What they see                                 | Likely cause                                                                                                                                                                                                                                                             |
| --------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `403` after the provider's login              | No group in the token matches the role map (check the claim name, GUID versus name, full group path), or the allow-file does not list them.                                                                                                                              |
| `400`                                         | The sign-in took longer than ten minutes, the page was opened in two tabs (the login cookie is single use), or the callback address does not match what was started. Start again from the login page.                                                                    |
| `401`                                         | The token failed a check: wrong issuer or audience, a clock more than a minute off, an unknown signing key, or UserInfo named another subject.                                                                                                                           |
| `503`                                         | The provider has a private address (the console refuses those), is unreachable or its key list cannot be read (Authentik without a signing key), UserInfo failed while the groups were missing from the token, or the controller that holds the shared sessions is down. |
| `429`                                         | Too many attempts from one address, or the console-wide limit of 60 sign-ins a minute. Wait a minute.                                                                                                                                                                    |
| Back at the login page right after signing in | The session lives on another UI instance. Use `--session-store controller`.                                                                                                                                                                                              |

The page the user sees is always generic. The log line has the reason code.
