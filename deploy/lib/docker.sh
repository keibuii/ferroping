# shellcheck shell=bash
# Every question setup.sh asks Docker, one function each. Keeping the exact commands
# here lets the tests answer them with a fake `docker`.

# require_docker: stop with a hint unless docker and Compose v2 work for this user.
require_docker() {
    command -v docker >/dev/null 2>&1 || die "docker is not installed"
    docker_reachable ||
        die "cannot reach the Docker daemon: run with sudo, or add your user to the docker group"
    compose_available ||
        die "Docker Compose v2 is missing (the 'docker compose' command): install docker-compose-plugin"
}

docker_reachable() { docker info --format '{{.ServerVersion}}' >/dev/null 2>&1; }

compose_available() { docker compose version --short >/dev/null 2>&1; }

# container_labels NAME: the container's labels as JSON; fails when there is none.
container_labels() {
    docker container inspect "$1" --format '{{json .Config.Labels}}' 2>/dev/null
}

# volume_compose_project NAME: the Compose project that created the volume (empty
# when Compose did not create it); fails when the volume does not exist.
volume_compose_project() {
    docker volume inspect "$1" --format '{{index .Labels "com.docker.compose.project"}}' 2>/dev/null
}

# list_networks: user-defined networks, one per line (bridge, host and none are left
# out: the default bridge has no DNS, so a proxy could not reach ferroping by name).
list_networks() {
    docker network ls --format '{{.Name}}' | grep -vxE 'bridge|host|none' || true
}

network_subnets() {
    docker network inspect "$1" --format '{{range .IPAM.Config}}{{.Subnet}} {{end}}'
}

# network_gateway NAME: the network's IPv4 gateway as a /32 network (ferroping's
# trusted_proxies takes networks only: a bare address is rejected at startup).
network_gateway() {
    local gw
    for gw in $(docker network inspect "$1" --format '{{range .IPAM.Config}}{{.Gateway}} {{end}}'); do
        [[ $gw == *.* ]] && { echo "$gw/32"; return 0; }
    done
    return 1
}

network_containers() {
    docker network inspect "$1" --format '{{range .Containers}}{{.Name}} {{end}}'
}

# find_proxy_container KIND: name of the first running container whose image name
# contains KIND (caddy or nginx); empty when none.
find_proxy_container() {
    local name image
    while IFS=$'\t' read -r name image; do
        [[ $image == *"$1"* ]] && { echo "$name"; return 0; }
    done < <(docker ps --format '{{.Names}}\t{{.Image}}' 2>/dev/null || true)
    return 0
}

container_network_mode() {
    docker container inspect "$1" --format '{{.HostConfig.NetworkMode}}'
}

container_networks() {
    docker container inspect "$1" --format '{{range $k, $v := .NetworkSettings.Networks}}{{$k}} {{end}}'
}

# ensure_network NAME: create the network unless it exists (Docker picks a free subnet).
ensure_network() {
    docker network inspect "$1" >/dev/null 2>&1 || docker network create "$1" >/dev/null
}

# compose_up ARGS...: start (or update) a Compose project; ARGS select it
# (--project-directory DIR, or -p NAME -f FILE... for an existing install).
compose_up() { docker compose "$@" up -d; }

compose_logs_tail() { docker compose "$@" logs --tail 30; }

# find_ferroping_container: the name of a container running the ferroping image (any
# tag), for installs whose container is not named "ferroping" (e.g. from examples/,
# named <project>-ferroping-1); empty when none.
find_ferroping_container() {
    local name image
    while IFS=$'\t' read -r name image; do
        [[ ${image,,} == ghcr.io/keibuii/ferroping* ]] && { echo "$name"; return 0; }
    done < <(docker ps -a --format '{{.Names}}\t{{.Image}}' 2>/dev/null || true)
    return 0
}

container_health() {
    docker container inspect "$1" --format '{{.State.Health.Status}}' 2>/dev/null
}

# wait_healthy NAME SECONDS: poll the container's health check until it reports
# healthy (status 0) or SECONDS pass (status 1). SETUP_HEALTH_TIMEOUT overrides SECONDS.
wait_healthy() {
    local name=$1 timeout=${SETUP_HEALTH_TIMEOUT:-$2} poll=${SETUP_POLL_SECONDS:-2}
    local deadline=$((SECONDS + timeout)) status
    while true; do
        status=$(container_health "$name" || true)
        [[ $status == healthy ]] && return 0
        ((SECONDS >= deadline)) && return 1
        printf '.'
        sleep "$poll"
    done
}
