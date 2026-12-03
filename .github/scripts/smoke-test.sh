#!/bin/sh
# Smoke-test a release binary the way a user would first run it.
#
#   .github/scripts/smoke-test.sh <path/to/ferroping> <linux/amd64|linux/arm64> <version>
#
# It runs the binary in busybox, a container with no CA certificates and no
# libc to lean on, so it also checks that a static binary really is static and
# that ferroping starts without system CA certificates (it falls back to the
# bundled ones and warns). Inside the container it checks: `--version`, that
# the server starts, `ferroping healthcheck`, `/readyz`, the bundled-CA
# warning, and a clean exit on SIGTERM. Needs Docker; QEMU for a foreign
# platform.
set -eu

bin=$1
platform=$2
version=$3
image="busybox:1.37@sha256:a7dbc319b1438115a207e11930dc4bb3e643dcb3ec0bdd694bb36cd8fad289ec"

inside=$(mktemp)
trap 'rm -f "$inside"' EXIT
cat > "$inside" <<'EOF'
set -u
fail() { echo "FAIL: $*"; echo "--- server log ---"; cat /tmp/log 2>/dev/null; exit 1; }

got=$(/ferroping --version) || fail "--version did not run"
[ "$got" = "ferroping $VERSION" ] || fail "--version printed '$got', expected 'ferroping $VERSION'"
echo "ok: $got"

/ferroping >/tmp/log 2>&1 &
pid=$!
# Up to 30 s: under QEMU a foreign binary starts slowly.
i=0
until /ferroping healthcheck >/dev/null 2>&1; do
    kill -0 "$pid" 2>/dev/null || fail "the server exited at startup"
    i=$((i + 1))
    [ "$i" -le 30 ] || fail "healthcheck still failing after 30 s"
    sleep 1
done
echo "ok: healthcheck"

ready=$(wget -qO- http://127.0.0.1:8000/readyz) || fail "/readyz did not answer 200"
[ "$ready" = "ok" ] || fail "/readyz answered '$ready'"
echo "ok: /readyz"

grep -q "CA certificates bundled" /tmp/log || fail "no warning about the bundled CA certificates"
echo "ok: bundled CA certificates used, with a warning"

kill -TERM "$pid"
wait "$pid"
code=$?
[ "$code" -eq 0 ] || fail "exit code $code after SIGTERM"
if grep -qi "panic" /tmp/log; then fail "the log mentions a panic"; fi
echo "ok: clean exit on SIGTERM"
EOF

# `docker cp` rather than a bind mount: Docker Desktop shares only some host
# directories, and a mount of any other one shows up empty in the container.
c=$(docker create --platform "$platform" \
    -e VERSION="$version" \
    -e FERROPING_LISTEN=127.0.0.1:8000 \
    -e FERROPING_DATA_DIR=/tmp/data \
    -e FERROPING_ADMIN_PASSWORD=smoke-test-only \
    "$image" sh /inside.sh)
docker cp "$bin" "$c:/ferroping" >/dev/null
docker cp "$inside" "$c:/inside.sh" >/dev/null
status=0
docker start -a "$c" || status=$?
docker rm "$c" >/dev/null
if [ "$status" -ne 0 ]; then
    echo "smoke test failed for $platform"
    exit "$status"
fi
echo "smoke test passed for $platform"
