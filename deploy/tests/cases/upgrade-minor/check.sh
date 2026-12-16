d=$WORK/install
expected=("container inspect ferroping --format {{json .Config.Labels}}"
  "compose -p ferroping -f $d/docker-compose.yml --project-directory $d exec -T ferroping /ferroping backup /data/backup-before-0.5-20261215-120000.db"
  "compose -p ferroping -f $d/docker-compose.yml --project-directory $d pull"
  "compose -p ferroping -f $d/docker-compose.yml --project-directory $d up -d"
  "container inspect ferroping --format {{.State.Health.Status}}")
last=0
for want in "${expected[@]}"; do
    n=$(grep -nxF -- "$want" docker-calls.txt | head -1 | cut -d: -f1)
    [[ -n $n ]] || { echo "missing call: $want"; exit 1; }
    ((n > last)) || { echo "out of order: $want"; exit 1; }
    last=$n
done
[[ ! -e docker-compose.yml && ! -e .env ]] || { echo "wrote setup files in the run dir"; exit 1; }
