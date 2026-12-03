#!/bin/sh
# Solo bundle smoke test (deploy/compose/compose.solo.yml). Assumes the stack is up under the
# compose project named in SOLO_PROJECT and COMPOSE says how to talk to it; run deploy/smoke.sh
# first for the checks the demo already has.
#   COMPOSE="docker compose -p wayhouse-solo-smoke ..." SOLO_PROJECT=wayhouse-solo-smoke sh deploy/solo-smoke.sh
set -eu
ENV_FILE="${COMPOSE_ENV_FILE:-deploy/compose/.env}"
# shellcheck disable=SC1090
. "$ENV_FILE"
: "${COMPOSE:?}" "${SOLO_PROJECT:?}"

fail() { echo "SOLO FAIL: $*" >&2; exit 1; }
retry() { # <desc> <cmd...> up to 60 s
  desc=$1; shift
  i=0
  until "$@" >/dev/null 2>&1; do
    i=$((i + 1))
    [ "$i" -ge 60 ] && fail "$desc (gave up after 60 s)"
    sleep 1
  done
  echo "ok: $desc"
}
# The env file is the one init.sh wrote: owner-only, random tokens, never overwritten.
[ "$(stat -c %a "$ENV_FILE")" = 600 ] || fail "$ENV_FILE is not mode 0600"
case "$WAYHOUSE_CONTROLLER_TOKEN$WAYHOUSE_UI_PASSWORD" in *change-me*) fail "an example token is in use" ;; esac
if sh "$(dirname "$0")/solo/init.sh" "$ENV_FILE" >/dev/null 2>&1; then fail "init.sh overwrote an existing env file"; fi
echo "ok: init wrote a 0600 env file with random tokens and refuses to overwrite it"
# The certificates init made: the private keys are owner-only on the host, the CA is public.
: "${WAYHOUSE_TLS_DIR:?the env file lacks WAYHOUSE_TLS_DIR}"
# SOLO_KEYS: the key files init wrote; the all-in-one layout has one (control.key).
SOLO_KEYS=${SOLO_KEYS:-controller.key aggregator.key}
for k in $SOLO_KEYS ca.key; do
  [ "$(stat -c %a "$WAYHOUSE_TLS_DIR/$k")" = 600 ] || fail "$WAYHOUSE_TLS_DIR/$k is not mode 0600"
done
echo "ok: init wrote the private keys with mode 0600"
CA="$WAYHOUSE_TLS_DIR/ca.pem"
# shellcheck disable=SC1091
. "$(dirname "$0")/docker-curl.sh"
curl() { dcurl --cacert /tls/ca.pem "$@"; }
CTRL=https://127.0.0.1:9901
UI=${UI_URL:-http://127.0.0.1:9903}
auth="Authorization: Bearer $WAYHOUSE_CONTROLLER_TOKEN"

# https from the first start: the controller answers over TLS (trusting only the init CA), a client
# that does not trust it is refused, and plain http gets no answer.
retry "controller serves https with the init certificate" curl -fsS "$CTRL/healthz"
if dcurl -fsS "$CTRL/healthz" >/dev/null 2>&1; then fail "the controller's certificate verified without the init CA"; fi
if command curl -fsS http://127.0.0.1:9901/healthz >/dev/null 2>&1; then fail "the controller answers plain http"; fi
echo "ok: the controller is https-only and its certificate chains to the init CA only"

# The plugin API is on.
retry "controller serves the plugin API" curl -fsS -H "$auth" "$CTRL/plugins"

# The keyring exists, is owner-only and belongs to the controller's user.
keys_vol="${SOLO_PROJECT}_solo-keys"
tls_vol="${SOLO_PROJECT}_solo-tls"
# Each private key sits only in its holder's volume (controller or aggregator); the volume the
# proxy, the UI and the seed step mount holds the CA and nothing else.
for k in $SOLO_KEYS; do
  case "$k" in aggregator.key) v=solo-tls-aggregator ;; *) v=solo-tls-controller ;; esac
  got=$(docker run --rm -v "${SOLO_PROJECT}_$v":/tls:ro busybox:1.37.0 stat -c '%a %u' "/tls/$k")
  [ "$got" = "600 65532" ] || fail "$v/$k is $got (want 600 65532)"
done
ca_mode=$(docker run --rm -v "$tls_vol":/tls:ro busybox:1.37.0 stat -c '%a %u' /tls/ca.pem)
[ "$ca_mode" = "644 65532" ] || fail "solo-tls/ca.pem is $ca_mode (want 644 65532)"
ca_files=$(docker run --rm -v "$tls_vol":/tls:ro busybox:1.37.0 ls /tls)
[ "$ca_files" = "ca.pem" ] || fail "the client TLS volume holds more than the CA: $ca_files"
echo "ok: the keys are 0600 and owned by 65532 inside the stack"
inspect_keys() {
  docker run --rm -v "$keys_vol":/keys:ro busybox:1.37.0 sh -c 'stat -c "%a %u" /keys/secret.keys; sha256sum /keys/secret.keys'
}
before=$(inspect_keys)
case "$before" in "600 65532"*) echo "ok: keyring is 0600 and owned by 65532" ;; *) fail "keyring mode/owner: $before" ;; esac

# Sealing works end to end: a stored secret is listed by name and its value is nowhere in the answer.
code=$(curl -s -o /dev/null -w '%{http_code}' -X PUT -H "$auth" -H 'content-type: application/json' \
  -d '{"value":"solo-smoke-value-1234"}' "$CTRL/secrets/solo-smoke")
[ "$code" = 200 ] || fail "PUT /secrets/solo-smoke gave HTTP $code"
list=$(curl -fsS -H "$auth" "$CTRL/secrets")
echo "$list" | grep -q '"solo-smoke"' || fail "the stored secret is not listed"
if echo "$list" | grep -q 'solo-smoke-value'; then fail "GET /secrets shows the value"; fi
echo "ok: a secret is sealed, listed by name, and never shown"

# All-in-one layout: one process holds all three listeners.
if [ -n "${UI_URL:-}" ]; then
  retry "the aggregator answers from the same process" curl -fsS "https://127.0.0.1:9902/healthz"
  retry "the UI answers over https from the same process" curl -fsS "$UI/healthz"
fi

# Pushing a config through the UI's BFF works with a session cookie.
cookie=$(curl -sS -D - -o /dev/null -X POST -H 'content-type: application/json' \
  -d "{\"password\":\"$WAYHOUSE_UI_PASSWORD\"}" "$UI/ui/login" | sed -n 's/^[Ss]et-[Cc]ookie: \([^;]*\).*/\1/p' | head -n 1)
[ -n "$cookie" ] || fail "ui login gave no session cookie"
code=$(curl -s -o /dev/null -w '%{http_code}' -H "Cookie: $cookie" -X POST --data-binary @deploy/compose/wayhouse.yaml "$UI/api/config")
[ "$code" = 200 ] || fail "POST /api/config through the UI gave HTTP $code"
echo "ok: a config pushed through the UI is accepted"

# A second start of the key step must not change the key.
$COMPOSE run --rm keys >/dev/null
after=$(inspect_keys)
[ "$before" = "$after" ] || fail "the keyring changed on a second run"
echo "ok: the keyring survives a second start unchanged"

# The controller restarts cleanly and still holds the secret.
$COMPOSE restart controller >/dev/null
retry "controller is healthy after a restart" curl -fsS "$CTRL/healthz"
curl -fsS -H "$auth" "$CTRL/secrets" | grep -q '"solo-smoke"' || fail "the secret is gone after a restart"
echo "ok: the secret survives a restart"

# No token, password or secret value in any log.
logs=$($COMPOSE logs --no-color 2>&1)
for v in "$WAYHOUSE_CONTROLLER_TOKEN" "$WAYHOUSE_PROXY_TOKEN" "$WAYHOUSE_AGENT_TOKEN" "$WAYHOUSE_UI_TOKEN" "$WAYHOUSE_AGGREGATOR_TOKEN" "$WAYHOUSE_INGEST_TOKEN" "$WAYHOUSE_UI_PASSWORD" solo-smoke-value-1234; do
  if printf '%s' "$logs" | grep -qF -- "$v"; then fail "a secret value appears in the logs"; fi
done
echo "ok: no token, password or secret value in the logs"

echo "SOLO PASS"
