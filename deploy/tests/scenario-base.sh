# Default answers of the fake docker: a reachable daemon with Compose v2, no
# ferroping container, no ferroping-data volume, no user networks, nothing running.
# A case's scenario.sh defines respond() and calls base_respond for anything else.
# shellcheck shell=bash

base_respond() {
    case "$*" in
        "info "*) echo "27.3.1" ;;
        "compose version"*) echo "2.29.7" ;;
        "container inspect "*) echo "Error: No such container" >&2; return 1 ;;
        "volume inspect "*) echo "Error: No such volume" >&2; return 1 ;;
        "network inspect "*) echo "Error: No such network" >&2; return 1 ;;
        "network ls"*) printf 'bridge\nhost\nnone\n' ;;
        *) return 0 ;;
    esac
}

respond() { base_respond "$@"; }
