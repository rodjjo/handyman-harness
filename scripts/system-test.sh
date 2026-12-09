#!/usr/bin/env bash
# End-to-end system test for handyman-harness.
#
# It builds the frontend, starts harness-httpd, and verifies over real HTTPS that
# the offline static bundle is served correctly: index.html, the local JS/CSS
# assets (no CDN), 404s, and the SPA fallback. It also proves the server really is
# TLS-only — a plaintext request is redirected to the same URL over HTTPS and never
# answered with the app. Tear down is automatic.
#
# It starts the container feature's **admin port** too, and checks the three sides of its mutual TLS:
# the certificate the deployment minted is accepted, a client without one is refused at the handshake,
# and a client **bundle exported** for another machine (`handyman-cert --client --ca-dir`, which
# `make client-cert` wraps) reaches the port using only the files and the relative names its
# instructions name.
set -euo pipefail

# Project root is the parent of this script's directory.
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

FRONTEND_DIR="$ROOT/frontend"
BUILD_DIR="$FRONTEND_DIR/build"
# Cargo's default home is used when it is writable; a read-only sandbox falls back to
# the project-local one (the same rule the Makefile uses).
if [ -z "${CARGO_HOME:-}" ]; then
    if [ -w "${HOME:-/nonexistent}/.cargo" ]; then
        CARGO_HOME="$HOME/.cargo"
    else
        CARGO_HOME="$ROOT/temp/cargo"
    fi
fi
RUSTC="${RUSTC:-rustc}"
export CARGO_HOME RUSTC
# npm's default cache is used when it is writable; a read-only sandbox falls back to
# the project-local one.
NPM_CACHE="${NPM_CACHE:-$(if [ -w "${HOME:-/nonexistent}/.npm" ]; then echo "$HOME/.npm"; else echo "$ROOT/temp/npm-cache"; fi)}"
BIN="$ROOT/target/debug/handyman-harness"
CERT_TOOL="$ROOT/target/debug/handyman-cert"
PORT="${SYSTEM_TEST_PORT:-8137}"
# The container feature's **admin port** (`specs/feature-sandboxed-containers.md` §6.1), served on a port
# of its own: the front end's `--port` and this are two doors onto the same machine, and the harness
# refuses to serve both on one. The test starts the harness with it on and checks both halves of the
# handshake below — the client certificate it minted is the only way in, and nothing without one is
# answered at all.
DOCKER_PORT="${SYSTEM_TEST_DOCKER_PORT:-8138}"
CONFIG="$ROOT/temp/system-test-config.yml"
# **The test's own database**, never the default (`temp/harness-db`). That default is the *operator's*
# own harness database — the one their running server serves — so a test that leaves it unset writes a
# `system-test-gpu` workspace into it on every run: the operator deletes it from the UI, and the next
# `make system-test` puts it back (reported live, twice). The test's own database, config, workspace
# and certificate are all under `temp/system-test-*`, and all of them are removed again on the way out.
DB_DIR="$ROOT/temp/system-test-db"
WS_DIR="$ROOT/temp/system-test-ws"
# The server speaks HTTPS only, so the test makes its own certificate and trusts the CA it prints —
# the same two steps an operator takes, without the `-k` shortcut that would hide a bad chain.
TLS_DIR="$ROOT/temp/system-test-tls"
CA="$TLS_DIR/ca.pem"
# A **client bundle exported for another machine** (`make client-cert`, §6.1): a pair minted from the
# deployment's CA into a folder of its own, with the CA beside it and the instructions. The directory is
# this test's own and is removed with the rest of them.
EXPORT_DIR="$ROOT/temp/system-test-client-bundle"
BASE="https://127.0.0.1:$PORT"
CURL=(curl -s --cacert "$CA")
TMP_INDEX="$(mktemp)"

PID=""
cleanup() {
  if [[ -n "$PID" ]]; then
    kill "$PID" 2>/dev/null || true
    wait "$PID" 2>/dev/null || true
  fi
  rm -f "$TMP_INDEX"
  # Everything this test made is its own, and it takes it with it: the operator's `temp/harness-db`
  # is never touched, and no `system-test-*` directory is left behind.
  rm -rf "$DB_DIR" "$WS_DIR" "$TLS_DIR" "$EXPORT_DIR"
}
trap cleanup EXIT

fail() {
  echo "FAIL: $1" >&2
  exit 1
}

echo "==> Building the frontend (npm run build)"
if [[ ! -d "$FRONTEND_DIR/node_modules" ]]; then
  npm install --no-fund --no-audit --cache "$NPM_CACHE" --prefix "$FRONTEND_DIR"
fi
( cd "$FRONTEND_DIR" && npm run build )
[[ -f "$BUILD_DIR/index.html" ]] || fail "frontend build did not produce build/index.html"

echo "==> Building the Rust workspace"
CARGO_HOME="$CARGO_HOME" RUSTC="$RUSTC" cargo build

# The bind settings come from the command line args (--ip/--port) via harness-config,
# which resolves them as args -> RDH_* env vars -> config.yml (read-only, never
# written back by the harness). We drop any stale config file *of the test's own* so
# the test proves the flags work on their own rather than relying on a persisted
# value — and never the operator's `temp/config.yml`, which is the default path.
rm -rf "$DB_DIR" "$WS_DIR"
rm -f "$CONFIG"

echo "==> Generating the TLS pair (handyman-cert) into $TLS_DIR"
rm -rf "$TLS_DIR"
"$CERT_TOOL" --out-dir "$TLS_DIR" >/dev/null || fail "handyman-cert did not produce a certificate"
[[ -f "$TLS_DIR/cert.pem" && -f "$TLS_DIR/key.pem" && -f "$CA" ]] || fail "the helper wrote no pair"

echo "==> Starting harness-httpd on $BASE"
"$BIN" --ip 127.0.0.1 --port "$PORT" --config "$CONFIG" --database-dir "$DB_DIR" \
  --docker-port "$DOCKER_PORT" \
  --tls-cert "$TLS_DIR/cert.pem" --tls-key "$TLS_DIR/key.pem" &
PID=$!

# Wait (up to ~5s) for the server to complete a TLS handshake with the generated CA.
for _ in $(seq 1 50); do
  "${CURL[@]}" -o /dev/null --max-time 1 "$BASE/" && break
  sleep 0.1
done

echo "==> Verifying the served frontend"

# 1. index.html: serves, contains the app, and links only LOCAL assets.
code=$("${CURL[@]}" -o "$TMP_INDEX" -w "%{http_code}" "$BASE/")
[[ "$code" == "200" ]] || fail "GET / expected 200, got $code"
grep -q 'id="root"' "$TMP_INDEX" || fail "index.html is missing the React root element"
grep -q 'href="./assets/[^"]*\.css"' "$TMP_INDEX" || fail "index.html does not link a local CSS asset"
grep -q 'src="./assets/[^"]*\.js"' "$TMP_INDEX" || fail "index.html does not link a local JS asset"

# 2. The local JS and CSS assets must load and be correct types.
js=$(grep -oE './assets/[^"]+\.js' "$TMP_INDEX" | head -1 | sed 's|^\./||')
css=$(grep -oE './assets/[^"]+\.css' "$TMP_INDEX" | head -1 | sed 's|^\./||')
[[ -n "$js" ]] || fail "no local JS asset found in index.html"
[[ -n "$css" ]] || fail "no local CSS asset found in index.html"

code=$("${CURL[@]}" -o /dev/null -w "%{http_code}" "$BASE/$js")
[[ "$code" == "200" ]] || fail "GET /$js expected 200, got $code"
ctype=$("${CURL[@]}" -o /dev/null -w "%{content_type}" "$BASE/$js")
[[ "$ctype" == *javascript* ]] || fail "JS asset content-type is '$ctype', expected a javascript content type"

code=$("${CURL[@]}" -o /dev/null -w "%{http_code}" "$BASE/$css")
[[ "$code" == "200" ]] || fail "GET /$css expected 200, got $code"
ctype=$("${CURL[@]}" -o /dev/null -w "%{content_type}" "$BASE/$css")
[[ "$ctype" == text/css* ]] || fail "CSS asset content-type is '$ctype', expected text/css*"

# 3. A missing asset returns 404.
code=$("${CURL[@]}" -o /dev/null -w "%{http_code}" "$BASE/assets/does-not-exist.js")
[[ "$code" == "404" ]] || fail "missing asset expected 404, got $code"

# 4. Unknown routes fall back to index.html (SPA deep-linking).
code=$("${CURL[@]}" -o /dev/null -w "%{http_code}" "$BASE/some/deep/route")
[[ "$code" == "200" ]] || fail "unknown route expected 200 (SPA fallback), got $code"

# 5. **The server is TLS-only, and plaintext is redirected to it.** A browser handed `host:port`
#    with no scheme asks for HTTP first, so the port answers with the HTTPS URL (301) instead of the
#    app — and the URL it names is the one that answers, which `curl -L` proves by following it with
#    the CA trusted. Nothing of the application is served in plaintext.
redirect_code=$(curl -s -o /dev/null -w "%{http_code}" --max-time 3 "http://127.0.0.1:$PORT/")
[[ "$redirect_code" == "301" ]] || fail "plaintext HTTP expected a 301 redirect, got '$redirect_code'"
redirect_to=$(curl -s -o /dev/null -w "%{redirect_url}" --max-time 3 "http://127.0.0.1:$PORT/")
[[ "$redirect_to" == "https://127.0.0.1:$PORT/" ]] \
  || fail "plaintext HTTP redirected to '$redirect_to', expected https://127.0.0.1:$PORT/"
if curl -s --max-time 3 "http://127.0.0.1:$PORT/api/skills" | grep -q "application/json"; then
  fail "the API was served in plaintext; the port must redirect, never serve"
fi
followed=$("${CURL[@]}" -L -o /dev/null -w "%{http_code}" --max-time 5 "http://127.0.0.1:$PORT/")
[[ "$followed" == "200" ]] || fail "following the plaintext redirect over HTTPS expected 200, got '$followed'"

# 6. A client that does not trust the CA is refused the handshake (the certificate is verified, not
#    merely present).
if curl -s -o /dev/null --max-time 3 "$BASE/" ; then
  fail "curl without --cacert accepted the certificate; the chain is not being verified"
fi

# 7. The workspace GPU switch round-trips over the API, and `GET /api/gpu` answers with what it
#    actually buys. The assertion is host-agnostic on purpose: a GPU host reports devices, a host
#    without one reports a reason — either is a valid answer, and an empty one is not.
WS_JSON=$("${CURL[@]}" -X POST "$BASE/api/workspaces" -H 'content-type: application/json' \
  -d "{\"name\":\"system-test-gpu\",\"path\":\"$WS_DIR\",\"create\":true}")
WS_ID=$(echo "$WS_JSON" | python3 -c "import json,sys; print(json.load(sys.stdin)['workspace']['id'])")
GPU_JSON=$("${CURL[@]}" -X PATCH "$BASE/api/workspaces/$WS_ID" -H 'content-type: application/json' -d '{"gpu":true}')
echo "$GPU_JSON" | python3 -c "
import json,sys
body = json.load(sys.stdin)
assert body.get('status') == 'ok', body
assert body.get('gpu') is True, body
"
SESSION_JSON=$("${CURL[@]}" -X POST "$BASE/api/sessions" -H 'content-type: application/json' \
  -d "{\"name\":\"system-test-gpu\",\"path\":\"$WS_ID\"}")
SESSION_ID=$(echo "$SESSION_JSON" | python3 -c "import json,sys; print(json.load(sys.stdin)['session']['id'])")
"${CURL[@]}" "$BASE/api/gpu?session_id=$SESSION_ID" | python3 -c "
import json,sys
body = json.load(sys.stdin)
assert body.get('workspace') is True, body
assert body.get('classes'), body
assert body.get('available') or body.get('reason'), 'a host with no GPU must say why: ' + str(body)
"

# 8. The per-workspace VM switch, and what this host can actually do with it
#    (specs/qemu-vms-specs.md). A workspace with the switch off must refuse the API
#    with a sentence; with it on, `GET /api/vms` must answer with an availability and
#    a reason when the host has no QEMU — either is a valid answer, an empty one is
#    not — the recipes must be there, and creating a machine on a host without QEMU
#    must fail with the sentence rather than pretending.
VM_OFF=$(curl -s --cacert "$CA" -o /dev/null -w "%{http_code}" "$BASE/api/vms?session_id=$SESSION_ID")
[[ "$VM_OFF" == "409" ]] || fail "GET /api/vms with the switch off expected 409, got $VM_OFF"

VM_JSON=$("${CURL[@]}" -X PATCH "$BASE/api/workspaces/$WS_ID" -H 'content-type: application/json' -d '{"vm":true}')
echo "$VM_JSON" | python3 -c "
import json,sys
body = json.load(sys.stdin)
assert body.get('status') == 'ok', body
assert body.get('vm') is True, body
"

"${CURL[@]}" "$BASE/api/vms?session_id=$SESSION_ID" | python3 -c "
import json,sys
body = json.load(sys.stdin)
assert body.get('status') == 'ok', body
assert body.get('workspace') is True, body
assert body.get('vms') == [], body
assert body.get('available') or body.get('reason'), 'a host with no QEMU must say why: ' + str(body)
"

"${CURL[@]}" "$BASE/api/vm-recipes?session_id=$SESSION_ID" | python3 -c "
import json,sys
body = json.load(sys.stdin)
assert body.get('status') == 'ok', body
recipes = body.get('recipes') or []
assert recipes, 'the shipped recipes must be listed: ' + str(body)
assert all(recipe.get('id') and recipe.get('arch') for recipe in recipes), recipes
"

# A machine cannot be created without QEMU, and the refusal names the problem (this
# container has no `qemu-system-*`: the honest answer is a sentence, not a traceback).
CREATE=$("${CURL[@]}" -X POST "$BASE/api/vms" -H 'content-type: application/json' \
  -d "{\"session_id\":\"$SESSION_ID\",\"name\":\"system-test-vm\",\"arch\":\"x86_64\",\"disk_gb\":1}")
echo "$CREATE" | python3 -c "
import json,sys
body = json.load(sys.stdin)
if body.get('status') == 'ok':
    # A host that *does* have QEMU: the machine is created and stopped, which is the
    # other valid answer.
    assert body['vm']['state'] == 'stopped', body
else:
    reason = body.get('error') or ''
    assert 'QEMU' in reason or 'qemu' in reason or 'qemu-img' in reason, body
"

# The bind settings came from the command line args (resolved by harness-config);
# the config file is read-only and is never written back, so there is nothing to
# verify on disk here.

# 9. The container feature's **admin port** (`specs/feature-sandboxed-containers.md` §6.1), which
#    `--docker-port` turns on: a second listener on a port of its own, mutual TLS with a client
#    certificate the **deployment minted** from its own CA (into `<db>/docker-admin`), and therefore a
#    surface nothing without a certificate can reach. Both halves are checked, because together they
#    are what makes "full container control on a port" safe to expose.
ADMIN_BASE="https://127.0.0.1:$DOCKER_PORT"
CLIENT_CERT="$DB_DIR/docker-admin/client.pem"
CLIENT_KEY="$DB_DIR/docker-admin/client-key.pem"
echo "==> Verifying the container admin port on $ADMIN_BASE"
[[ -f "$CLIENT_CERT" && -f "$CLIENT_KEY" ]] || fail "the harness minted no admin client pair in $DB_DIR/docker-admin"
ADMIN_CURL=(curl -s --cacert "$CA" --cert "$CLIENT_CERT" --key "$CLIENT_KEY")
# The listener is up when it answers; the file is minted before it binds, so this waits on the port.
ADMIN_OK=""
for _ in $(seq 1 50); do
  ADMIN_OK=$("${ADMIN_CURL[@]}" --max-time 1 "$ADMIN_BASE/_ping" || true)
  [[ "$ADMIN_OK" == "OK" ]] && break
  sleep 0.1
done
[[ "$ADMIN_OK" == "OK" ]] || fail "the admin port did not answer _ping with the minted client certificate (got: ${ADMIN_OK:-nothing})"
# …and a client with **no** certificate is refused at the handshake, so no request is ever parsed: the
# certificate *is* the authorization.
if curl -s -o /dev/null --max-time 3 --cacert "$CA" "$ADMIN_BASE/_ping"; then
  fail "the admin port answered a client with no certificate; mutual TLS is not in force"
fi
# An **exported bundle** (`make client-cert`, the same helper by hand) is what a machine that has never
# seen this checkout gets: a client pair minted from the deployment's CA into a folder of its own, the
# CA's **public** certificate beside it (a client cannot verify the server without it) and the
# instructions. The exported files are then used from **inside** that folder and by the relative names
# the instructions give — the way an operator runs them — because a bundle that only works from the
# directory it was made in would be no bundle at all.
rm -rf "$EXPORT_DIR"
"$CERT_TOOL" --client system-test --out-dir "$EXPORT_DIR" --ca-dir "$TLS_DIR" \
  --admin-host 127.0.0.1 --admin-port "$DOCKER_PORT" >/dev/null \
  || fail "handyman-cert did not export a client bundle to $EXPORT_DIR"
for file in ca.pem client.pem client-key.pem HOW-TO-USE.txt; do
  [[ -f "$EXPORT_DIR/$file" ]] || fail "the exported bundle has no $file"
done
if [[ -f "$EXPORT_DIR/ca-key.pem" ]]; then
  fail "the CA's private key was exported with the client bundle; it is the file that mints more"
fi
cmp -s "$EXPORT_DIR/ca.pem" "$CA" || fail "the exported CA is not the deployment's own"
grep -q "host=tcp://127.0.0.1:$DOCKER_PORT,ca=ca.pem,cert=client.pem,key=client-key.pem" "$EXPORT_DIR/HOW-TO-USE.txt" \
  || fail "the instructions do not carry the context line for $ADMIN_BASE"
grep -q "reserved admin workspace" "$EXPORT_DIR/HOW-TO-USE.txt" \
  || fail "the instructions do not say which workspace the operator's port acts in"
# The port answers the same request with **no** header at all: it always acts in its own internal
# workspace, which is the whole reason the header was removed.
EXPORT_OK="$(cd "$EXPORT_DIR" && curl -s --cacert ca.pem --cert client.pem --key client-key.pem \
  --max-time 3 "$ADMIN_BASE/_ping" || true)"
[[ "$EXPORT_OK" == "OK" ]] || fail "the exported client bundle did not reach the admin port (got: ${EXPORT_OK:-nothing})"
# The one header this port used to read is refused **by name** now: a client that names a workspace and
# silently gets another one is worse than a sentence.
REFUSED="$(curl -s --cacert "$CA" --cert "$CLIENT_CERT" --key "$CLIENT_KEY" --max-time 3 \
  -H "x-harness-workspace: $WS_ID" "$ADMIN_BASE/containers/json" || true)"
grep -q "not read any more" <<<"$REFUSED" \
  || fail "the admin port still reads x-harness-workspace (got: ${REFUSED:-nothing})"
# A route the API does not serve is refused **by name** rather than silently answered, and the harness's
# own API says how an operator connects a docker client (the port, the CA, the client pair, the line).
"${CURL[@]}" "$BASE/api/container-admin" | python3 -c "
import json,sys
body = json.load(sys.stdin)
assert body.get('enabled') is True, body
assert int(body.get('port')) == $DOCKER_PORT, body
assert body.get('context_command', '').startswith('docker context create'), body
"

echo
echo "PASS: harness-httpd served the offline frontend correctly, and the container admin port answered its operator — the minted pair and an exported bundle — and nobody without a certificate"
