#!/usr/bin/env bash
# Upgrade cost of the migrations after 0001, in Docker: build a v0.1 database of
# about 1.2 GB (bench/migration/build_v01.sql, needs sqlite3 on the host), start
# ferroping on it with --cpus=1 --memory=1g, and report:
#   - the migration time, from the server's "database migrations done" log line;
#   - peak memory: the process's VmHWM, and the container's cgroup memory.peak
#     (which also counts the page cache of the database file, so it can sit at
#     the limit without any OOM; memory.events says whether the OOM killer ran);
#   - peak disk of the data volume (DB + WAL), sampled every 2 s;
#   - the health status over time (the image's HEALTHCHECK has --start-period=10m);
#   - that a ping and the migrated history read back afterwards.
#
#   bench/migrate.sh
#   FP_IMAGE=name:tag LOADGEN_IMAGE=name:tag VOLUME=name bench/migrate.sh
#
# Needs a Colima Docker host (it reads cgroup files through `colima ssh`).
# Uses about 1.2 GB on the host (the built file, deleted at the end) and up to
# about 2.5 GB in the Docker VM (the volume, removed at the end). Output goes
# to bench/out/migration/.
set -uo pipefail
cd "$(dirname "$0")/.."
FP_IMAGE=${FP_IMAGE:-}
LOADGEN_IMAGE=${LOADGEN_IMAGE:-ferroping-loadgen:bench}
VOLUME=${VOLUME:-fpbench-migrate}
NET=fpbench-migrate
C=fpb-migrate
OUT=bench/out/migration
mkdir -p "$OUT"

if [ -z "$FP_IMAGE" ]; then
  FP_IMAGE=ferroping:bench
  docker build -q -t "$FP_IMAGE" . >/dev/null
fi
docker build -q -t "$LOADGEN_IMAGE" bench/loadgen >/dev/null

# 1. The v0.1 database, with 0001 marked as applied the way sqlx records it.
sum=$(shasum -a 384 migrations/0001_init.sql | cut -d' ' -f1)
cat > "$OUT/sqlx.sql" <<SQL
CREATE TABLE IF NOT EXISTS _sqlx_migrations (
  version BIGINT PRIMARY KEY, description TEXT NOT NULL,
  installed_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
  success BOOLEAN NOT NULL, checksum BLOB NOT NULL, execution_time BIGINT NOT NULL);
INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time)
VALUES (1, 'init', 1, X'$sum', 1000000);
SQL
rm -f "$OUT/old.db" "$OUT/old.db-wal" "$OUT/old.db-shm"
sqlite3 "$OUT/old.db" < bench/migration/build_v01.sql >/dev/null
ls -l "$OUT/old.db"

cleanup() {
  docker rm -f "$C" fpb-migrate-copy >/dev/null 2>&1 || true
  docker volume rm -f "$VOLUME" >/dev/null 2>&1 || true
  docker network rm "$NET" >/dev/null 2>&1 || true
  rm -f "$OUT/old.db" "$OUT/old.db-wal" "$OUT/old.db-shm"
}
trap cleanup EXIT
cleanup_container() { docker rm -f "$C" fpb-migrate-copy >/dev/null 2>&1 || true; }
cleanup_container
docker volume rm -f "$VOLUME" >/dev/null 2>&1
docker network inspect "$NET" >/dev/null 2>&1 || docker network create "$NET" >/dev/null

# 2. Into a fresh volume owned by the image's user (65532).
docker create --name fpb-migrate-copy -v "$VOLUME":/data alpine:3 chown -R 65532:65532 /data >/dev/null
docker cp "$OUT/old.db" fpb-migrate-copy:/data/ferroping.db
docker start -a fpb-migrate-copy && docker rm fpb-migrate-copy >/dev/null
rm -f "$OUT/old.db"

# 3. Start ferroping on it and sample until it is healthy (or 12 minutes).
docker run -d --name "$C" --network "$NET" --cpus=1 --memory=1g \
  -v "$VOLUME":/data -e FERROPING_API_KEY=bench -e RUST_LOG=info \
  -e FERROPING_LISTEN=0.0.0.0:7464 -e FERROPING_BASE_URL="http://$C:7464" \
  "$FP_IMAGE" >/dev/null
t0=$(date +%s)
id=$(docker inspect -f '{{.Id}}' "$C")
cg=$(colima ssh -- sh -c "ls -d /sys/fs/cgroup/docker/$id /sys/fs/cgroup/system.slice/docker-$id.scope 2>/dev/null | head -1")
vdir=$(docker volume inspect -f '{{.Mountpoint}}' "$VOLUME")
echo "t health state cgroup_bytes volume_kB" > "$OUT/samples"
peak_disk=0; done_t=
while :; do
  t=$(( $(date +%s) - t0 ))
  h=$(docker inspect -f '{{if .State.Health}}{{.State.Health.Status}}{{end}} {{.State.Status}}' "$C")
  m=$(colima ssh -- sudo cat "$cg/memory.current" 2>/dev/null)
  dk=$(colima ssh -- sudo du -sk "$vdir" 2>/dev/null | cut -f1)
  [ -n "$dk" ] && [ "$dk" -gt "$peak_disk" ] && peak_disk=$dk
  echo "$t $h $m $dk" >> "$OUT/samples"
  [ -z "$done_t" ] && docker logs "$C" 2>&1 | grep -q 'database migrations done' && done_t=$t
  case "$h" in *exited*|*dead*) echo "!! container stopped"; break ;; esac
  case "$h" in healthy*) [ -n "$done_t" ] && break ;; esac
  [ "$t" -gt 720 ] && { echo "!! not healthy after 12 minutes"; break; }
  sleep 2
done
pid=$(docker inspect -f '{{.State.Pid}}' "$C")
{
  echo "image          $FP_IMAGE $(docker image inspect --format '{{.Id}}' "$FP_IMAGE")"
  echo "migration      $(docker logs "$C" 2>&1 | grep 'database migrations done' | grep -o '"elapsed_ms":[0-9]*')"
  echo "health         $h (seen ~${t}s after start; any 'unhealthy' is in $OUT/samples)"
  echo "process peak   $(colima ssh -- sudo grep VmHWM /proc/"$pid"/status | tr -s ' \t' ' ')"
  echo "cgroup peak    $(colima ssh -- sudo cat "$cg/memory.peak") bytes"
  echo "cgroup events  $(colima ssh -- sudo cat "$cg/memory.events" | tr '\n' ' ')"
  echo "volume peak    ${peak_disk} kB (2 s samples)"
  w() { docker run --rm --network "$NET" --entrypoint wget "$LOADGEN_IMAGE" -qO- \
          --header 'Authorization: Bearer bench' "$@"; }
  echo "ping           $(w -S "http://$C:7464/ping/00000001-1111-4000-9000-000000000001" 2>&1 | grep -m1 HTTP)"
  echo "history        $(w "http://$C:7464/api/v1/checks/00000001-0000-4000-8000-000000000001/pings?limit=100" | grep -o '"kind"' | wc -l) pings read back (limit 100)"
  w "http://$C:7464/metrics" | grep -E '^ferroping_(checks_unreadable|writer_errors_total|merge_errors_total) '
} | tee "$OUT/result.txt"
docker logs "$C" > "$OUT/server.log" 2>&1
docker stop -t 30 "$C" >/dev/null
docker run --rm -v "$VOLUME":/data alpine:3 ls -l /data | tee -a "$OUT/result.txt"
