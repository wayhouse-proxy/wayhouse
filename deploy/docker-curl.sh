# Sourced by smoke.sh and solo-smoke.sh. `dcurl ARGS...` runs curl 8.23 in a container on the host
# network: its OpenSSL (3.5 or newer) verifies the ML-DSA-65 certificates `init` writes by default,
# which the runner's own curl (OpenSSL 3.0) cannot. $WAYHOUSE_TLS_DIR is mounted at /tls (so
# `--cacert /tls/ca.pem`) and the current directory at /work, both read-only, as the caller's user
# (the mktemp directory is mode 0700). Keep the tag equal to the `seed` image in docker-compose.yml.
CURL_IMAGE=curlimages/curl:8.23.0
dcurl() {
  docker run --rm --network host --user "$(id -u):$(id -g)" \
    -v "$WAYHOUSE_TLS_DIR:/tls:ro" -v "$PWD:/work:ro" -w /work "$CURL_IMAGE" "$@"
}
