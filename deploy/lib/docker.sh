# shellcheck shell=bash
# Every question setup.sh asks Docker, one function each. Keeping the exact commands
# here lets the tests answer them with a fake `docker`.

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
