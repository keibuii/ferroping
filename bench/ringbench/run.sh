#!/usr/bin/env bash
# Run ringbench in Docker, pinned to one CPU like bench/run.sh, for every
# strategy x workload. Results go to bench/out/ringbench/ (git-ignored).
# A bigbody run writes a ~2.5 GB database: keep ~3 GB free for the volume.
set -euo pipefail
cd "$(dirname "$0")"
STRATEGIES=${STRATEGIES:-"retention modulo logical slim compact"}
WORKLOADS=${WORKLOADS:-"uniform mixed bigbody"}
CHECKS=${CHECKS:-50000}
KEEP=${KEEP:-100}
DURATION=${DURATION:-90}
RETENTION_INTERVAL=${RETENTION_INTERVAL:-30}
MERGE_GROUP=${MERGE_GROUP:-0}
CPU=${CPU:-1}
OUT=${OUT:-../out/ringbench}
mkdir -p "$OUT"
docker build -q -t ferroping-ringbench:bench . >/dev/null
docker volume create ringbench-data >/dev/null
for w in $WORKLOADS; do
  for s in $STRATEGIES; do
    docker run --rm --cpuset-cpus="$CPU" --cpus=1 --memory=1g \
      -v ringbench-data:/data ferroping-ringbench:bench \
      --strategy "$s" --workload "$w" --checks "$CHECKS" --keep "$KEEP" \
      --duration "$DURATION" --retention-interval "$RETENTION_INTERVAL" \
      --merge-group "$MERGE_GROUP" \
      | tee "$OUT/$w-$s.txt"
  done
done
docker volume rm ringbench-data >/dev/null
