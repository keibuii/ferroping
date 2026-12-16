# Default answers of the fake docker: a reachable daemon with Compose v2, no
# ferroping container, no ferroping-data volume, no user networks, nothing running.
# A case's scenario.sh defines respond() and calls base_respond for anything else.
# shellcheck shell=bash

base_respond() {
    case "$*" in
        "info "*) echo "27.3.1" ;;
        "compose version"*) echo "2.29.7" ;;
        "container inspect "*" --format {{.State.Health.Status}}") echo "${HEALTH:-healthy}" ;;
        "container inspect "*) echo "Error: No such container" >&2; return 1 ;;
        "volume inspect "*) echo "Error: No such volume" >&2; return 1 ;;
        "network inspect "*) echo "Error: No such network" >&2; return 1 ;;
        "network ls"*) printf 'bridge\nhost\nnone\n' ;;
        *) return 0 ;;
    esac
}

# world_respond: answers from variables a scenario.sh sets (all optional):
#   RUNNING                 docker ps lines, "name\timage\n" (printf %b escapes)
#   NETWORKS                user network names, space-separated (bridge/host/none are implied)
#   NET_<n>_SUBNETS         subnets of network <n> (dashes in <n> become underscores)
#   NET_<n>_GATEWAYS        its gateways
#   NET_<n>_MEMBERS         its containers
#   CNET_<c>_MODE           NetworkMode of container <c> (default: bridge)
#   CNET_<c>_NETS           networks of container <c>
#   FERROPING_LABELS        labels JSON of an existing ferroping container (unset: none)
#   INSTALL_NAME            that container's name (default: ferroping)
#   ALL_CONTAINERS          docker ps -a lines, "name\timage\n"
#   HEALTH                  health of the ferroping container (default: healthy)
#   VOLUME_PROJECT          when set (even empty), volume ferroping-data exists with
#                           this com.docker.compose.project label
# Anything else goes to base_respond.
world_respond() {
    local var
    case "$*" in
        "ps --format "*) printf '%b' "${RUNNING:-}" ;;
        "ps -a --format "*) printf '%b' "${ALL_CONTAINERS:-}" ;;
        "network ls --format "*)
            printf 'bridge\nhost\nnone\n'
            for var in ${NETWORKS:-}; do echo "$var"; done
            ;;
        "network inspect "*" --format "*Subnet*) var=NET_${3//-/_}_SUBNETS; echo "${!var-}" ;;
        "network inspect "*" --format "*Gateway*) var=NET_${3//-/_}_GATEWAYS; echo "${!var-}" ;;
        "network inspect "*" --format "*Containers*) var=NET_${3//-/_}_MEMBERS; echo "${!var-}" ;;
        "network inspect "*) [[ " ${NETWORKS:-} " == *" $3 "* ]] ;;
        "container inspect "*" --format {{json .Config.Labels}}")
            [[ -v FERROPING_LABELS && $3 == "${INSTALL_NAME:-ferroping}" ]] ||
                { echo "Error: No such container" >&2; return 1; }
            echo "$FERROPING_LABELS"
            ;;
        "container inspect "*" --format {{.HostConfig.NetworkMode}}") var=CNET_${3//-/_}_MODE; echo "${!var:-bridge}" ;;
        "container inspect "*" --format "*NetworkSettings.Networks*) var=CNET_${3//-/_}_NETS; echo "${!var-}" ;;
        "volume inspect ferroping-data "*)
            [[ -v VOLUME_PROJECT ]] || return 1
            echo "$VOLUME_PROJECT"
            ;;
        *) base_respond "$@" ;;
    esac
}

respond() { world_respond "$@"; }
