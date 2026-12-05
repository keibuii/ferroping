#!/usr/bin/env bash
# Benchmark ferroping in Docker with CPU and memory limits.
#
#   bench/run.sh            # all scenarios
#   bench/run.sh plain      # one of: plain tls caddy caddy-unix caddy-http
#                           # caddy-http-unix nginx nginx-unix
#
# caddy-unix (not in the default list) is caddy with ferroping on a Unix socket:
# ferroping listens on unix:/sock/ferroping.sock in the volume SOCK_VOLUME (default
# fpbench-sock, chowned to the image's user 65532 so it can create the socket; Caddy
# runs as root and can connect), and Caddy proxies to `unix//sock/ferroping.sock`.
# No FERROPING_TRUSTED_PROXIES: a Unix-socket peer is always trusted, and Caddy
# replaces X-Forwarded-For with the load generator's address, so that is the
# stored client IP. ferroping has no TCP port there, so the health wait and every
# /metrics read go through Caddy (MURL=https://fpb-caddy); the numbers are still
# ferroping's own counters.
#
# caddy-http and caddy-http-unix (not in the default list) are caddy and caddy-unix
# with a plain-HTTP site (`http://fpb-caddy`): no TLS between the load generator and
# Caddy, to compare Caddy with nginx on equal terms.
#
# nginx and nginx-unix (not in the default list) put nginx (NGINX_IMAGE, default
# nginx:stable-alpine) in front instead, with plain HTTP from the load generator,
# worker_processes 1 and the upstream settings of examples/nginx.conf (keepalive 64,
# HTTP/1.1, X-Forwarded-For $remote_addr). nginx's workers run as the image's
# non-root user `nginx`. In nginx-unix that user joins a group with gid 65532
# (ferroping's), and ferroping sets FERROPING_UNIX_SOCKET_MODE=660: the documented
# setup for a proxy that is not root (systemd: Group=www-data). /metrics then goes
# through nginx, whose bench config has no /metrics restriction.
#
# Every invocation starts from a fresh, empty data volume and creates CHECKS
# checks (an old volume or ids.txt could come from an older schema or ping URL).
# The scenarios of one invocation then share that volume.
#
#   RETENTION_INTERVAL=60   retention_interval_secs for the measured runs, with
#                           retention passes logged at debug level
#   PREFILL=1               before the scenarios, warm up with pings until the DB
#                           holds PREFILL_PINGS (default 120) pings per check, with
#                           retention off, so the first measured pass has real work
#                           (at most PREFILL_ROUNDS rounds of 30 s, default 20)
#   SAMPLE_SECS=2           sample /metrics every N seconds during each run into
#                           bench/out/<scenario>.samples (for saved/s over time)
#   SHUFFLE=1               ping the checks in random order instead of creation
#                           order (round-robin then touches scattered `checks` pages)
#   METRICS_TOKEN=...       sets metrics_token and scrapes /metrics with it
#   FLIP_CHECKS=100         in the measured runs, pings to the first N checks alternate
#                           /fail and success, so each of them flips the check
#                           (exercises flips under load; the prefill never flips)
#   FP_IMAGE=name:tag       use this ferroping image instead of building ferroping:bench
#                           from this checkout (e.g. one built from another commit)
#   LOADGEN_IMAGE=name:tag  tag for the load generator image (default ferroping-loadgen:bench)
#   VOLUME=name             data volume (default fpbench-data); removed and recreated
#   BODY_BYTES=200          send every ping (prefill and measured) as a POST with a body
#                           of this many bytes (default 0: GET, no body)
#   KEPT=10000              pings_kept_per_check, for the prefill and the measured runs
#   CACHE_MB=64             sqlite_cache_mb for the measured runs (the prefill keeps the
#                           default, so every value starts from the same database)
#   WRITER_CACHE_MB=256     writer_cache_mb for the measured runs (same rule)
#   FLIP_WATCH=1            during each measured run, also run `loadgen flips`: timed
#                           flips on checks of its own, each timed from its ping until
#                           the API's flip list shows it (bench/out/<scenario>.flips)
#   FLIP_INTERVAL_MS=1000   mean gap between two timed flips
#   WARMUP=1                (default) before each measured run, ping every check once
#                           (`loadgen warmup`) and wait until the writer has saved them,
#                           so the one-time `new -> up` flip of every new check is over
#                           before the measured window starts: saved/s and the rest then
#                           measure steady state. The warm-up's length goes to
#                           bench/out/<scenario>.warmup. WARMUP=0 measures from the first
#                           ping, as every run before 2026-12-04 did (bimodal when paced)
#   READS=4                 during each measured run, also run `loadgen reads` at this
#                           concurrency: GET /api/v1/checks/{id}/pings?limit=READ_LIMIT
#                           (default 100) on random checks (bench/out/<scenario>.reads)
#
# At the end ferroping is stopped gracefully (WAL checkpointed) and the database
# files in the volume are listed, for the on-disk size.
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
MURL=http://fpb-ferroping:7464  # where ferroping's own /metrics is, per scenario
CADDY_IMAGE=${CADDY_IMAGE:-caddy:2}
NGINX_IMAGE=${NGINX_IMAGE:-nginx:stable-alpine}
RETENTION_INTERVAL=${RETENTION_INTERVAL:-}
PREFILL=${PREFILL:-0}
PREFILL_PINGS=${PREFILL_PINGS:-120}
PREFILL_ROUNDS=${PREFILL_ROUNDS:-20}
SAMPLE_SECS=${SAMPLE_SECS:-0}
SHUFFLE=${SHUFFLE:-0}
METRICS_TOKEN=${METRICS_TOKEN:-}
FLIP_CHECKS=${FLIP_CHECKS:-0}
FP_IMAGE=${FP_IMAGE:-}
LOADGEN_IMAGE=${LOADGEN_IMAGE:-ferroping-loadgen:bench}
VOLUME=${VOLUME:-fpbench-data}
SOCK_VOLUME=${SOCK_VOLUME:-fpbench-sock}
BODY_BYTES=${BODY_BYTES:-0}
KEPT=${KEPT:-}
CACHE_MB=${CACHE_MB:-}
WRITER_CACHE_MB=${WRITER_CACHE_MB:-}
FLIP_WATCH=${FLIP_WATCH:-0}
FLIP_INTERVAL_MS=${FLIP_INTERVAL_MS:-1000}
READS=${READS:-0}
READ_LIMIT=${READ_LIMIT:-100}
WARMUP=${WARMUP:-1}

log() { printf '\n== %s\n' "$*" >&2; }
# Graceful stop: ferroping drains its write queue and checkpoints the WAL.
cleanup() {
  docker rm -f fpb-sampler >/dev/null 2>&1 || true
  docker stop -t 30 fpb-ferroping fpb-caddy fpb-nginx >/dev/null 2>&1 || true
  docker rm -f fpb-ferroping fpb-caddy fpb-nginx >/dev/null 2>&1 || true
}
trap cleanup EXIT

log "building images"
if [ -z "$FP_IMAGE" ]; then
  FP_IMAGE=ferroping:bench
  docker build -q -t "$FP_IMAGE" . >/dev/null
fi
docker build -q -t "$LOADGEN_IMAGE" bench/loadgen >/dev/null
docker network inspect "$NET" >/dev/null 2>&1 || docker network create "$NET" >/dev/null

# What was measured: the commit and the exact images, for RESULTS.md.
{
  echo "date        $(date -u +%Y-%m-%dT%H:%M:%SZ)"
  echo "commit      $(git rev-parse HEAD)"
  echo "uncommitted $(git status --porcelain --untracked-files=no | awk '{print $2}' | tr '\n' ' ')"
  echo "ferroping   $FP_IMAGE $(docker image inspect --format '{{.Id}}' "$FP_IMAGE")"
  echo "loadgen     $LOADGEN_IMAGE $(docker image inspect --format '{{.Id}}' "$LOADGEN_IMAGE")"
  echo "settings    CHECKS=$CHECKS CONCURRENCY=$CONCURRENCY DURATION=$DURATION RATE=$RATE" \
       "RETENTION_INTERVAL=${RETENTION_INTERVAL:-default} PREFILL=$PREFILL SAMPLE_SECS=$SAMPLE_SECS" \
       "SHUFFLE=$SHUFFLE FLIP_CHECKS=$FLIP_CHECKS BODY_BYTES=$BODY_BYTES KEPT=${KEPT:-default} CACHE_MB=${CACHE_MB:-default} WRITER_CACHE_MB=${WRITER_CACHE_MB:-default}" \
       "FLIP_WATCH=$FLIP_WATCH READS=$READS READ_LIMIT=$READ_LIMIT WARMUP=$WARMUP"
  echo "host load   $(uptime | sed 's/.*load average[s]*: //')"
} > "$OUT/meta.txt"
cat "$OUT/meta.txt" >&2

if [ ! -f "$OUT/cert.pem" ]; then
  openssl req -x509 -newkey rsa:2048 -nodes -days 30 -subj "/CN=fpb-ferroping" \
    -addext "subjectAltName=DNS:fpb-ferroping" \
    -keyout "$OUT/key.pem" -out "$OUT/cert.pem" 2>/dev/null
  chmod 644 "$OUT/key.pem"
fi
caddyfile() { # upstream
  cat <<CADDY
{
	auto_https disable_redirects
}
https://fpb-caddy {
	tls internal
	reverse_proxy $1
}
CADDY
}
caddyfile fpb-ferroping:7464 > "$OUT/Caddyfile"
caddyfile unix//sock/ferroping.sock > "$OUT/Caddyfile.unix"
caddyfile_http() { # upstream
  cat <<CADDY
http://fpb-caddy {
	reverse_proxy $1
}
CADDY
}
caddyfile_http fpb-ferroping:7464 > "$OUT/Caddyfile.http"
caddyfile_http unix//sock/ferroping.sock > "$OUT/Caddyfile.http-unix"
# The whole nginx.conf, so worker_processes is 1 whatever the image's default.
nginxconf() { # upstream
  cat <<NGINX
user nginx;
worker_processes 1;
error_log /var/log/nginx/error.log warn;
events { worker_connections 1024; }
http {
    access_log off;
    upstream ferroping {
        server $1;
        keepalive 64;
    }
    server {
        listen 80;
        proxy_http_version 1.1;
        proxy_set_header Connection "";
        proxy_set_header Host \$host;
        proxy_set_header X-Forwarded-For \$remote_addr;
        proxy_set_header X-Forwarded-Proto \$scheme;
        client_max_body_size 1m;
        location / { proxy_pass http://ferroping; }
    }
}
NGINX
}
nginxconf fpb-ferroping:7464 > "$OUT/nginx.conf"
nginxconf unix:/sock/ferroping.sock > "$OUT/nginx-unix.conf"

loadgen() {
  docker run --rm --network "$NET" --cpuset-cpus="$LOADGEN_CPU" \
    -v "$PWD/$OUT:/out" "$LOADGEN_IMAGE" "$@"
}

start_ferroping() { # healthz-url|- extra-docker-args...   (- = do not wait)
  local health=$1; shift
  cleanup
  docker run -d --name fpb-ferroping --network "$NET" \
    --cpuset-cpus="$SERVER_CPU" --cpus=1 --memory="$MEMORY" \
    -v "$VOLUME":/data -v "$PWD/$OUT:/certs:ro" \
    -e FERROPING_API_KEY=bench -e FERROPING_BASE_URL=http://fpb-ferroping:7464 \
    -e FERROPING_LISTEN=0.0.0.0:7464 \
    "${FP_ENV[@]}" "$@" "$FP_IMAGE" >/dev/null
  [ "$health" = "-" ] || wait_healthy "$health"
}

wait_healthy() { # healthz-url
  local health=$1
  for _ in $(seq 1 100); do
    docker run --rm --network "$NET" --entrypoint wget "$LOADGEN_IMAGE" \
      -qO- --no-check-certificate "$health" >/dev/null 2>&1 && return 0
    sleep 0.2
  done
  docker logs fpb-ferroping; exit 1
}

# Settings for every measured ferroping container (the prefill sets its own).
FP_ENV=(-e RUST_LOG=warn)
if [ -n "$RETENTION_INTERVAL" ]; then
  FP_ENV=(-e "FERROPING_RETENTION_INTERVAL_SECS=$RETENTION_INTERVAL"
          -e "RUST_LOG=warn,ferroping::tasks::retention=debug")
fi
KEPT_ENV=()
[ -n "$KEPT" ] && KEPT_ENV=(-e "FERROPING_PINGS_KEPT_PER_CHECK=$KEPT")
FP_ENV+=(${KEPT_ENV[@]+"${KEPT_ENV[@]}"})
[ -n "$CACHE_MB" ] && FP_ENV+=(-e "FERROPING_SQLITE_CACHE_MB=$CACHE_MB")
[ -n "$WRITER_CACHE_MB" ] && FP_ENV+=(-e "FERROPING_WRITER_CACHE_MB=$WRITER_CACHE_MB")
AUTH=()
if [ -n "$METRICS_TOKEN" ]; then
  FP_ENV+=(-e "FERROPING_METRICS_TOKEN=$METRICS_TOKEN")
  AUTH=(--header "Authorization: Bearer $METRICS_TOKEN")
fi

# One counter from ferroping's /metrics.
metric() {
  docker run --rm --network "$NET" --entrypoint wget "$LOADGEN_IMAGE" \
    -qO- --no-check-certificate ${AUTH[@]+"${AUTH[@]}"} "$MURL/metrics" | awk -v m="$1" '$1 == m {print $2}'
}

# Background sampler, pinned to the load generator's CPU so it does not take
# ferroping's. One line per sample: wall-clock seconds, VM uptime (sub-second),
# writer events, writer batches, WAL bytes, staged pings.
start_sampler() { # name
  [ "$SAMPLE_SECS" != "0" ] || return 0
  docker rm -f fpb-sampler >/dev/null 2>&1 || true
  docker run -d --name fpb-sampler --network "$NET" --cpuset-cpus="$LOADGEN_CPU" \
    -v "$PWD/$OUT:/out" --entrypoint sh "$LOADGEN_IMAGE" -c '
      echo "epoch uptime events batches wal_bytes staged" > "/out/$1.samples"
      while :; do
        m=$(wget -qO- --no-check-certificate ${3:+"$3"} "$2/metrics") || m=
        read -r up _ < /proc/uptime
        echo "$m" | awk -v e="$(date +%s)" -v u="$up" "
          \$1==\"ferroping_writer_events_total\" {ev=\$2}
          \$1==\"ferroping_writer_batches_total\" {b=\$2}
          \$1==\"ferroping_db_wal_size_bytes\" {w=\$2}
          \$1==\"ferroping_pings_staged\" {s=\$2}
          END {print e, u, ev, b, w, s}" >> "/out/$1.samples"
        sleep "$4"
      done' sh "$1" "$MURL" "${METRICS_TOKEN:+--header=Authorization: Bearer $METRICS_TOKEN}" "$SAMPLE_SECS" >/dev/null
}
stop_sampler() { docker rm -f fpb-sampler >/dev/null 2>&1 || true; }

# Process RSS (what the program itself holds) and cgroup memory (docker stats,
# which also counts the kernel's cache of the SQLite file).
rss() { docker top "$1" -eo pid,rss | awk 'NR>1 {s+=$2} END {printf "%.1fMiB", s/1024}'; }
cgmem() { docker stats --no-stream --format '{{.MemUsage}}' "$1" | cut -d/ -f1 | tr -d ' '; }
cpu() { docker stats --no-stream --format '{{.CPUPerc}}' "$1"; }

# A fresh volume and fresh checks on every invocation: a reused volume could hold
# an older schema, and an old ids.txt older ping URLs (ids instead of ping keys).
cleanup
docker volume rm -f "$VOLUME" >/dev/null
rm -f "$OUT/ids.txt"
start_ferroping http://fpb-ferroping:7464/healthz
log "creating $CHECKS checks"
loadgen setup --base http://fpb-ferroping:7464 --api-key bench --count "$CHECKS" --out /out/ids.txt
if [ "$SHUFFLE" = "1" ]; then
  docker run --rm -v "$PWD/$OUT:/out" --entrypoint sh "$LOADGEN_IMAGE" \
    -c 'shuf /out/ids.txt > /out/ids.shuf && mv /out/ids.shuf /out/ids.txt'
fi

if [ "$PREFILL" = "1" ]; then
  # Retention off during the warm-up, so every check ends with more pings than
  # pings_kept_per_check (100). Round-robin spreads them evenly.
  want=$((CHECKS * PREFILL_PINGS))
  FP_SAVE=("${FP_ENV[@]}"); FP_ENV=(-e RUST_LOG=warn -e FERROPING_RETENTION_INTERVAL_SECS=86400
          ${KEPT_ENV[@]+"${KEPT_ENV[@]}"})
  start_ferroping http://fpb-ferroping:7464/healthz
  FP_ENV=("${FP_SAVE[@]}")
  log "prefill: $want pings"
  # Bounded: PREFILL_ROUNDS rounds of 30 s (default 20, enough for 10 000 checks;
  # 100 000 checks at ~12k saved/s need ~30 for 100 pings each).
  for try in $(seq 1 $((PREFILL_ROUNDS + 1))); do
    have=$(metric ferroping_writer_events_total)
    [ "${have:-0}" -ge "$want" ] && break
    if [ "$try" = $((PREFILL_ROUNDS + 1)) ]; then
      echo "!! prefill: only ${have:-0} of $want events saved after $PREFILL_ROUNDS rounds" >&2; exit 1
    fi
    loadgen run --base http://fpb-ferroping:7464 --ids /out/ids.txt --concurrency "$CONCURRENCY" \
      --duration 30 --rate 0 --body-bytes "$BODY_BYTES" > /dev/null
  done
  [ "$(metric ferroping_writer_errors_total)" = "0" ] || { echo "!! prefill: write errors" >&2; exit 1; }
  log "prefill done: $(metric ferroping_writer_events_total) events saved"
fi

# Steady state: one accepted ping per check (on new checks, each is a `new -> up`
# flip, committed with synchronous = FULL), then wait until no check is `new`, the
# writer queue is empty and the saved-event count has stopped moving. Bounded.
warmup() { # name base
  local name=$1 base=$2 w0 t0 prev="" now fresh
  w0=$(metric ferroping_writer_events_total)
  t0=$(date +%s)
  log "$name: warm-up, one ping per check"
  loadgen warmup --base "$base" --ids /out/ids.txt --concurrency "$CONCURRENCY" --insecure \
    > "$OUT/$name.warmup"
  for _ in $(seq 1 120); do
    now=$(metric ferroping_writer_events_total)
    fresh=$(metric 'ferroping_checks{status="new"}')  # absent when there are none
    if [ "${now:-0}" -ge "$((w0 + CHECKS))" ] && [ "$now" = "$prev" ] \
       && [ "${fresh:-0}" = "0" ] && [ "$(metric ferroping_writer_queue_depth)" = "0" ]; then
      echo "warmup_total_s $(( $(date +%s) - t0 )) (until saved and quiet)" >> "$OUT/$name.warmup"
      cat "$OUT/$name.warmup" >&2
      return 0
    fi
    prev=$now
    sleep 1
  done
  echo "!! $name: warm-up did not drain in 120 s" >&2; exit 1
}

run_scenario() { # name base container-to-measure...
  local name=$1 base=$2; shift 2
  [ "$WARMUP" = "1" ] && warmup "$name" "$base"
  sleep 3
  local idle; idle=$(rss fpb-ferroping)
  local idle_cg; idle_cg=$(cgmem fpb-ferroping)
  local w0; w0=$(metric ferroping_writer_events_total)
  start_sampler "$name"
  local t0; t0=$(date +%s)
  log "$name: load for ${DURATION}s at concurrency $CONCURRENCY rate ${RATE:-max} (idle RSS $idle)"
  loadgen run --base "$base" --ids /out/ids.txt --concurrency "$CONCURRENCY" \
    --duration "$DURATION" --rate "$RATE" --flip-checks "$FLIP_CHECKS" --body-bytes "$BODY_BYTES" \
    --insecure > "$OUT/$name.txt" &
  local pid=$!
  local side=()
  if [ "$FLIP_WATCH" = "1" ]; then
    loadgen flips --base "$base" --api-key bench --duration "$((DURATION - 5))" \
      --interval-ms "$FLIP_INTERVAL_MS" --out "/out/$name.flip-samples" --insecure > "$OUT/$name.flips" &
    side+=($!)
  fi
  if [ "$READS" != "0" ]; then
    loadgen reads --base "$base" --api-key bench --concurrency "$READS" --limit "$READ_LIMIT" \
      --duration "$((DURATION - 5))" --insecure > "$OUT/$name.reads" &
    side+=($!)
  fi
  sleep $((DURATION / 2))
  local load_rss; load_rss=$(rss fpb-ferroping)
  local load_cg; load_cg=$(cgmem fpb-ferroping)
  local load_cpu; load_cpu=$(cpu fpb-ferroping)
  local extra=""
  for c in "$@"; do extra="$extra $c-rss=$(rss "$c") $c-cpu=$(cpu "$c")"; done
  wait $pid
  for p in ${side[@]+"${side[@]}"}; do wait "$p"; done
  local t1; t1=$(date +%s)
  stop_sampler
  local w1; w1=$(metric ferroping_writer_events_total)
  local errors; errors=$(metric ferroping_writer_errors_total)
  # Present only on builds that have them (the flip delay since Task 5 of the
  # 0002 work, the conflict counter with migration 0002).
  local flip_delay; flip_delay=$(metric ferroping_flip_commit_delay_max_seconds)
  local conflicts; conflicts=$(metric ferroping_ping_number_conflicts_total)
  local merge_errors; merge_errors=$(metric ferroping_merge_errors_total)
  local fails; fails=$(metric 'ferroping_pings_total{kind="fail"}')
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
    [ "$FLIP_CHECKS" != "0" ] && echo "fail_pings    ${fails:-n/a} (since start)"
    [ -n "$flip_delay" ] && echo "flip_commit_delay_max $flip_delay s"
    [ -n "$conflicts" ] && echo "ping_number_conflicts $conflicts"
    [ -n "$merge_errors" ] && echo "merge_errors  $merge_errors (since start)"
    [ -n "$extra" ] && echo "extra        $extra"
    if [ -s "$OUT/$name.samples" ]; then
      # saved/s between consecutive samples: shows dips (e.g. retention passes).
      # Only intervals inside the load window count (1 s margin at each end, for
      # clock skew between this host and the Docker VM); the samples file keeps all.
      awk -v t0="$((t0 + 1))" -v t1="$((t1 - 1))" '
           NR == 1 { next }
           $3 != "" && p != "" && $2 > t && pe >= t0 && $1 <= t1 {
             r = ($3 - p) / ($2 - t); if (n == 0 || r < lo) lo = r; if (r > hi) hi = r; n++ }
           $3 != "" { p = $3; t = $2; pe = $1 }
           END { if (n) printf "sampled       %d intervals under load, saved/s min %.0f max %.0f\n", n, lo, hi }' \
        "$OUT/$name.samples"
    fi
  } >> "$OUT/$name.txt"
  cat "$OUT/$name.txt"
  [ "$FLIP_WATCH" = "1" ] && { echo "-- timed flips"; cat "$OUT/$name.flips"; }
  [ "$READS" != "0" ] && { echo "-- reads"; cat "$OUT/$name.reads"; }
  docker logs fpb-ferroping > "$OUT/$name.log" 2>&1 || true
  if [ "${errors:-0}" != "0" ]; then
    echo "!! $name: $errors failed write batches — numbers above are not valid" >&2
    docker logs fpb-ferroping 2>&1 | grep -m3 ERROR >&2
    exit 1
  fi
}

for s in $SCENARIOS; do
  case $s in
    plain)
      start_ferroping http://fpb-ferroping:7464/healthz
      run_scenario plain http://fpb-ferroping:7464 ;;
    tls)
      MURL=https://fpb-ferroping:8443
      start_ferroping https://fpb-ferroping:8443/healthz -e FERROPING_LISTEN=0.0.0.0:8443 \
        -e FERROPING_TLS_CERT=/certs/cert.pem -e FERROPING_TLS_KEY=/certs/key.pem
      run_scenario tls https://fpb-ferroping:8443 ;;
    caddy)
      MURL=http://fpb-ferroping:7464
      start_ferroping http://fpb-ferroping:7464/healthz -e FERROPING_TRUSTED_PROXIES=172.16.0.0/12
      docker run -d --name fpb-caddy --network "$NET" --cpuset-cpus="$SERVER_CPU" \
        -v "$PWD/$OUT/Caddyfile:/etc/caddy/Caddyfile:ro" "$CADDY_IMAGE" >/dev/null
      sleep 2
      run_scenario caddy https://fpb-caddy fpb-caddy ;;
    caddy-unix)
      MURL=https://fpb-caddy
      docker volume create "$SOCK_VOLUME" >/dev/null
      docker run --rm -v "$SOCK_VOLUME":/sock --entrypoint chown "$LOADGEN_IMAGE" 65532:65532 /sock
      start_ferroping - -v "$SOCK_VOLUME":/sock -e FERROPING_LISTEN=unix:/sock/ferroping.sock
      docker run -d --name fpb-caddy --network "$NET" --cpuset-cpus="$SERVER_CPU" \
        -v "$SOCK_VOLUME":/sock -v "$PWD/$OUT/Caddyfile.unix:/etc/caddy/Caddyfile:ro" \
        "$CADDY_IMAGE" >/dev/null
      wait_healthy https://fpb-caddy/healthz
      run_scenario caddy-unix https://fpb-caddy fpb-caddy ;;
    caddy-http)
      MURL=http://fpb-ferroping:7464
      start_ferroping http://fpb-ferroping:7464/healthz -e FERROPING_TRUSTED_PROXIES=172.16.0.0/12
      docker run -d --name fpb-caddy --network "$NET" --cpuset-cpus="$SERVER_CPU" \
        -v "$PWD/$OUT/Caddyfile.http:/etc/caddy/Caddyfile:ro" "$CADDY_IMAGE" >/dev/null
      wait_healthy http://fpb-caddy/healthz
      run_scenario caddy-http http://fpb-caddy fpb-caddy ;;
    caddy-http-unix)
      MURL=http://fpb-caddy
      docker volume create "$SOCK_VOLUME" >/dev/null
      docker run --rm -v "$SOCK_VOLUME":/sock --entrypoint chown "$LOADGEN_IMAGE" 65532:65532 /sock
      start_ferroping - -v "$SOCK_VOLUME":/sock -e FERROPING_LISTEN=unix:/sock/ferroping.sock
      docker run -d --name fpb-caddy --network "$NET" --cpuset-cpus="$SERVER_CPU" \
        -v "$SOCK_VOLUME":/sock -v "$PWD/$OUT/Caddyfile.http-unix:/etc/caddy/Caddyfile:ro" \
        "$CADDY_IMAGE" >/dev/null
      wait_healthy http://fpb-caddy/healthz
      run_scenario caddy-http-unix http://fpb-caddy fpb-caddy ;;
    nginx)
      MURL=http://fpb-ferroping:7464
      start_ferroping http://fpb-ferroping:7464/healthz -e FERROPING_TRUSTED_PROXIES=172.16.0.0/12
      docker run -d --name fpb-nginx --network "$NET" --cpuset-cpus="$SERVER_CPU" \
        -v "$PWD/$OUT/nginx.conf:/etc/nginx/nginx.conf:ro" "$NGINX_IMAGE" >/dev/null
      wait_healthy http://fpb-nginx/healthz
      run_scenario nginx http://fpb-nginx fpb-nginx ;;
    nginx-unix)
      MURL=http://fpb-nginx
      docker volume create "$SOCK_VOLUME" >/dev/null
      docker run --rm -v "$SOCK_VOLUME":/sock --entrypoint sh "$LOADGEN_IMAGE" \
        -c 'chown 65532:65532 /sock && chmod 0750 /sock'
      start_ferroping - -v "$SOCK_VOLUME":/sock -e FERROPING_LISTEN=unix:/sock/ferroping.sock \
        -e FERROPING_UNIX_SOCKET_MODE=660
      # The worker user `nginx` joins gid 65532; `user nginx;` applies it (initgroups).
      docker run -d --name fpb-nginx --network "$NET" --cpuset-cpus="$SERVER_CPU" \
        -v "$SOCK_VOLUME":/sock -v "$PWD/$OUT/nginx-unix.conf:/etc/nginx/nginx.conf:ro" \
        --entrypoint sh "$NGINX_IMAGE" \
        -c "addgroup -S -g 65532 ferroping && addgroup nginx ferroping && exec nginx -g 'daemon off;'" \
        >/dev/null
      wait_healthy http://fpb-nginx/healthz
      run_scenario nginx-unix http://fpb-nginx fpb-nginx ;;
    *) echo "unknown scenario $s" >&2; exit 64 ;;
  esac
done

# Graceful stop (WAL checkpointed into the main file), then the on-disk size.
cleanup
log "database files in $VOLUME (bytes)"
docker run --rm -v "$VOLUME":/data --entrypoint sh "$LOADGEN_IMAGE" -c 'ls -l /data; du -sk /data' \
  | tee "$OUT/db-size.txt"
