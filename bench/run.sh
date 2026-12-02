#!/usr/bin/env bash
# Benchmark ferroping in Docker with CPU and memory limits.
#
#   bench/run.sh            # all scenarios
#   bench/run.sh plain      # one of: plain tls caddy
#
# Layout: ferroping (and Caddy, in the caddy scenario) are pinned to CPU 0;
# the load generator is pinned to CPU 1, so it does not steal ferroping's CPU.
# Needs a Docker host with at least 2 CPUs. Raw output goes to bench/out/.
set -euo pipefail
cd "$(dirname "$0")/.."

CHECKS=${CHECKS:-100000}
CONCURRENCY=${CONCURRENCY:-64}
DURATION=${DURATION:-30}
MEMORY=${MEMORY:-1g}
SERVER_CPU=${SERVER_CPU:-0}
LOADGEN_CPU=${LOADGEN_CPU:-1}
NET=fpbench
OUT=bench/out
mkdir -p "$OUT"
SCENARIOS=${*:-plain tls caddy}
CADDY_IMAGE=${CADDY_IMAGE:-caddy:2}

log() { printf '\n== %s\n' "$*" >&2; }
cleanup() { docker rm -f fpb-ferroping fpb-caddy >/dev/null 2>&1 || true; }
trap cleanup EXIT

log "building images"
docker build -q -t ferroping:bench . >/dev/null
docker build -q -t ferroping-loadgen:bench bench/loadgen >/dev/null
docker network inspect "$NET" >/dev/null 2>&1 || docker network create "$NET" >/dev/null

if [ ! -f "$OUT/cert.pem" ]; then
  openssl req -x509 -newkey rsa:2048 -nodes -days 30 -subj "/CN=fpb-ferroping" \
    -addext "subjectAltName=DNS:fpb-ferroping" \
    -keyout "$OUT/key.pem" -out "$OUT/cert.pem" 2>/dev/null
  chmod 644 "$OUT/key.pem"
fi
cat > "$OUT/Caddyfile" <<'CADDY'
{
	auto_https disable_redirects
}
https://fpb-caddy {
	tls internal
	reverse_proxy fpb-ferroping:8000
}
CADDY

loadgen() {
  docker run --rm --network "$NET" --cpuset-cpus="$LOADGEN_CPU" \
    -v "$PWD/$OUT:/out" ferroping-loadgen:bench "$@"
}

start_ferroping() { # healthz-url extra-docker-args...
  local health=$1; shift
  cleanup
  docker run -d --name fpb-ferroping --network "$NET" \
    --cpuset-cpus="$SERVER_CPU" --cpus=1 --memory="$MEMORY" \
    -v fpbench-data:/data -v "$PWD/$OUT:/certs:ro" \
    -e FERROPING_API_KEY=bench -e FERROPING_BASE_URL=http://fpb-ferroping:8000 \
    -e RUST_LOG=warn "$@" ferroping:bench >/dev/null
  for _ in $(seq 1 100); do
    docker run --rm --network "$NET" --entrypoint wget ferroping-loadgen:bench \
      -qO- --no-check-certificate "$health" >/dev/null 2>&1 && return 0
    sleep 0.2
  done
  docker logs fpb-ferroping; exit 1
}

rss() { docker stats --no-stream --format '{{.MemUsage}}' "$1" | cut -d/ -f1 | tr -d ' '; }
cpu() { docker stats --no-stream --format '{{.CPUPerc}}' "$1"; }

# One-time: 100k checks in a volume shared by every scenario.
if [ ! -s "$OUT/ids.txt" ] || [ "$(wc -l < "$OUT/ids.txt")" -lt $((CHECKS - 1)) ]; then
  docker volume rm -f fpbench-data >/dev/null
  start_ferroping http://fpb-ferroping:8000/healthz
  log "creating $CHECKS checks"
  loadgen setup --base http://fpb-ferroping:8000 --api-key bench --count "$CHECKS" --out /out/ids.txt
fi

run_scenario() { # name base container-to-measure...
  local name=$1 base=$2; shift 2
  sleep 3
  local idle; idle=$(rss fpb-ferroping)
  log "$name: load for ${DURATION}s at concurrency $CONCURRENCY (idle RSS $idle)"
  loadgen run --base "$base" --ids /out/ids.txt --concurrency "$CONCURRENCY" \
    --duration "$DURATION" --insecure > "$OUT/$name.txt" &
  local pid=$!
  sleep $((DURATION / 2))
  local load_rss; load_rss=$(rss fpb-ferroping)
  local load_cpu; load_cpu=$(cpu fpb-ferroping)
  local extra=""
  for c in "$@"; do extra="$extra $c-rss=$(rss "$c") $c-cpu=$(cpu "$c")"; done
  wait $pid
  {
    echo "idle_rss      $idle"
    echo "load_rss      $load_rss"
    echo "load_cpu      $load_cpu"
    [ -n "$extra" ] && echo "extra        $extra"
  } >> "$OUT/$name.txt"
  cat "$OUT/$name.txt"
}

for s in $SCENARIOS; do
  case $s in
    plain)
      start_ferroping http://fpb-ferroping:8000/healthz
      run_scenario plain http://fpb-ferroping:8000 ;;
    tls)
      start_ferroping https://fpb-ferroping:8443/healthz -e FERROPING_LISTEN=0.0.0.0:8443 \
        -e FERROPING_TLS_CERT=/certs/cert.pem -e FERROPING_TLS_KEY=/certs/key.pem
      run_scenario tls https://fpb-ferroping:8443 ;;
    caddy)
      start_ferroping http://fpb-ferroping:8000/healthz -e FERROPING_TRUSTED_PROXIES=172.16.0.0/12
      docker run -d --name fpb-caddy --network "$NET" --cpuset-cpus="$SERVER_CPU" \
        -v "$PWD/$OUT/Caddyfile:/etc/caddy/Caddyfile:ro" "$CADDY_IMAGE" >/dev/null
      sleep 2
      run_scenario caddy https://fpb-caddy fpb-caddy ;;
    *) echo "unknown scenario $s" >&2; exit 64 ;;
  esac
done
