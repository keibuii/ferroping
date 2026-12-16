d=$WORK/install
c="compose -p examples -f $d/docker-compose.yml --project-directory $d"
for want in "$c exec -T ferroping /ferroping backup /data/backup-before-0.5-20261215-120000.db" "$c pull" "$c up -d" \
    "container inspect examples-ferroping-1 --format {{.State.Health.Status}}"; do
    grep -qxF -- "$want" docker-calls.txt || { echo "missing call: $want"; cat docker-calls.txt; exit 1; }
done
