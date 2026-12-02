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
RATE=${RATE:-0}   # 0 = as fast as possible (overload); e.g. RATE=20000 for a paced run
MEMORY=${MEMORY:-1g}
SERVER_CPU=${SERVER_CPU:-0}
LOADGEN_CPU=${LOADGEN_CPU:-1}
NET=fpbench
OUT=bench/out
mkdir -p "$OUT"
SCENARIOS=${*:-plain tls caddy}
MURL=http://fpb-ferroping:8000  # where ferroping's own /metrics is, per scenario
CADDY_IMAGE=${CADDY_IMAGE:-caddy:2}

log() { printf '\n== %s\n' "$*" >&2; }
# Graceful stop: ferroping drains its write queue and checkpoints the WAL.
cleanup() {
  docker stop -t 30 fpb-ferroping fpb-caddy >/dev/null 2>&1 || true
  docker rm -f fpb-ferroping fpb-caddy >/dev/null 2>&1 || true
}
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

# One counter from ferroping's /metrics.
metric() {
  docker run --rm --network "$NET" --entrypoint wget ferroping-loadgen:bench \
    -qO- --no-check-certificate "$MURL/metrics" | awk -v m="$1" '$1 == m {print $2}'
}

# Process RSS (what the program itself holds) and cgroup memory (docker stats,
# which also counts the kernel's cache of the SQLite file).
rss() { docker top "$1" -eo pid,rss | awk 'NR>1 {s+=$2} END {printf "%.1fMiB", s/1024}'; }
cgmem() { docker stats --no-stream --format '{{.MemUsage}}' "$1" | cut -d/ -f1 | tr -d ' '; }
cpu() { docker stats --no-stream --format '{{.CPUPerc}}' "$1"; }

# One-time: 100k checks in a volume shared by every scenario.
# Recreate when the id list or the volume is missing, or the size changed.
if [ ! -s "$OUT/ids.txt" ] || ! docker volume inspect fpbench-data >/dev/null 2>&1 \
   || [ "$(wc -l < "$OUT/ids.txt")" -lt $((CHECKS - 1)) ] \
   || [ "$(wc -l < "$OUT/ids.txt")" -gt "$CHECKS" ]; then
  docker volume rm -f fpbench-data >/dev/null
  start_ferroping http://fpb-ferroping:8000/healthz
  log "creating $CHECKS checks"
  loadgen setup --base http://fpb-ferroping:8000 --api-key bench --count "$CHECKS" --out /out/ids.txt
fi

run_scenario() { # name base container-to-measure...
  local name=$1 base=$2; shift 2
  sleep 3
  local idle; idle=$(rss fpb-ferroping)
  local idle_cg; idle_cg=$(cgmem fpb-ferroping)
  local w0; w0=$(metric ferroping_writer_events_total)
  log "$name: load for ${DURATION}s at concurrency $CONCURRENCY rate ${RATE:-max} (idle RSS $idle)"
  loadgen run --base "$base" --ids /out/ids.txt --concurrency "$CONCURRENCY" \
    --duration "$DURATION" --rate "$RATE" --insecure > "$OUT/$name.txt" &
  local pid=$!
  sleep $((DURATION / 2))
  local load_rss; load_rss=$(rss fpb-ferroping)
  local load_cg; load_cg=$(cgmem fpb-ferroping)
  local load_cpu; load_cpu=$(cpu fpb-ferroping)
  local extra=""
  for c in "$@"; do extra="$extra $c-rss=$(rss "$c") $c-cpu=$(cpu "$c")"; done
  wait $pid
  local w1; w1=$(metric ferroping_writer_events_total)
  local errors; errors=$(metric ferroping_writer_errors_total)
  {
    # Rows actually committed to SQLite during the load window: the honest
    # throughput number (2xx/s also counts pings still waiting in the queue).
    echo "saved/s       $(( (w1 - w0) / DURATION ))"
    echo "write_errors  $errors"
    echo "idle_rss      $idle"
    echo "idle_cgroup   $idle_cg"
    echo "load_rss      $load_rss"
    echo "load_cgroup   $load_cg"
    echo "load_cpu      $load_cpu"
    [ -n "$extra" ] && echo "extra        $extra"
  } >> "$OUT/$name.txt"
  cat "$OUT/$name.txt"
  if [ "${errors:-0}" != "0" ]; then
    echo "!! $name: $errors failed write batches — numbers above are not valid" >&2
    docker logs fpb-ferroping 2>&1 | grep -m3 ERROR >&2
    exit 1
  fi
}

for s in $SCENARIOS; do
  case $s in
    plain)
      start_ferroping http://fpb-ferroping:8000/healthz
      run_scenario plain http://fpb-ferroping:8000 ;;
    tls)
      MURL=https://fpb-ferroping:8443
      start_ferroping https://fpb-ferroping:8443/healthz -e FERROPING_LISTEN=0.0.0.0:8443 \
        -e FERROPING_TLS_CERT=/certs/cert.pem -e FERROPING_TLS_KEY=/certs/key.pem
      run_scenario tls https://fpb-ferroping:8443 ;;
    caddy)
      MURL=http://fpb-ferroping:8000
      start_ferroping http://fpb-ferroping:8000/healthz -e FERROPING_TRUSTED_PROXIES=172.16.0.0/12
      docker run -d --name fpb-caddy --network "$NET" --cpuset-cpus="$SERVER_CPU" \
        -v "$PWD/$OUT/Caddyfile:/etc/caddy/Caddyfile:ro" "$CADDY_IMAGE" >/dev/null
      sleep 2
      run_scenario caddy https://fpb-caddy fpb-caddy ;;
    *) echo "unknown scenario $s" >&2; exit 64 ;;
  esac
done
