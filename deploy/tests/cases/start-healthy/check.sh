# The container is started in this folder, then its health is read.
tail -2 docker-calls.txt | head -1 | grep -qx "compose --project-directory $(pwd -P) up -d" || { echo "no compose up as second-to-last call"; exit 1; }
tail -1 docker-calls.txt | grep -q 'container inspect ferroping --format {{.State.Health.Status}}' || { echo "no health check last"; exit 1; }
password=$(sed -n 's/^FERROPING_ADMIN_PASSWORD=//p' .env)
# The summary comes in this order.
last=0
for want in "Admin password: $password" "reverse_proxy ferroping:7464" "https://ping.example.com/livez" \
    "docker compose pull && docker compose up -d" "back up the ferroping-data volume" "secret.key"; do
    n=$(grep -nF -- "$want" "$OUTPUT" | tail -1 | cut -d: -f1)
    [[ -n $n ]] || { echo "missing: $want"; exit 1; }
    ((n >= last)) || { echo "out of order: $want"; exit 1; }
    last=$n
done
