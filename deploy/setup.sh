#!/usr/bin/env bash
# ferroping deploy kit: installs ferroping with Docker Compose.
#
# Run it in the folder you want the install in (for example /opt/ferroping):
#
#   sudo ./setup.sh
#
# It asks how ferroping should run (standalone HTTPS, or behind your reverse proxy),
# writes .env (random secrets, never overwritten) and docker-compose.yml into the
# current folder, starts the container, and prints the config to paste into your proxy.
#
# Test hooks (environment): SETUP_NOW (timestamp), SETUP_POLL_SECONDS,
# SETUP_HEALTH_TIMEOUT. Users never need them.
set -euo pipefail

# The release job replaces this with the image tag of the release (e.g. 0.5).
FERROPING_IMAGE_TAG="__IMAGE_TAG__"

SCRIPT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=deploy/lib/ui.sh
. "$SCRIPT_DIR/lib/ui.sh"
# shellcheck source=deploy/lib/docker.sh
. "$SCRIPT_DIR/lib/docker.sh"
# shellcheck source=deploy/lib/render.sh
. "$SCRIPT_DIR/lib/render.sh"

MODE='' DOMAIN='' EMAIL='' TIMEZONE='' IMAGE_TAG=''

image_tag() {
    # Split so the release job's substitution never rewrites this comparison.
    if [[ $FERROPING_IMAGE_TAG == "__IMAGE""_TAG__" ]]; then
        warn "the image tag is not stamped (running from a git checkout?): using 'latest'"
        IMAGE_TAG=latest
    else
        IMAGE_TAG=$FERROPING_IMAGE_TAG
    fi
}

check_preconditions() {
    command -v docker >/dev/null 2>&1 || die "docker is not installed"
    docker_reachable ||
        die "cannot reach the Docker daemon: run with sudo, or add your user to the docker group"
    compose_available ||
        die "Docker Compose v2 is missing (the 'docker compose' command): install docker-compose-plugin"
}

# normalize_domain TEXT: lowercase, without scheme or trailing slash; fails when the
# rest is not a host name.
normalize_domain() {
    local d=${1,,}
    d=${d#http://}
    d=${d#https://}
    while [[ $d == */ ]]; do d=${d%/}; done
    [[ $d =~ ^[a-z0-9]([a-z0-9-]*[a-z0-9])?(\.[a-z0-9]([a-z0-9-]*[a-z0-9])?)+$ ]] || return 1
    printf '%s' "$d"
}

host_timezone() {
    local tz=''
    command -v timedatectl >/dev/null 2>&1 && tz=$(timedatectl show -p Timezone --value 2>/dev/null || true)
    [[ -z $tz && -r /etc/timezone ]] && tz=$(head -n1 /etc/timezone)
    printf '%s' "${tz:-UTC}"
}

ports_in_use_warning() {
    command -v ss >/dev/null 2>&1 || return 0
    local listening
    listening=$(ss -ltnH 2>/dev/null || true)
    if grep -Eq '[:.](80|443)[[:space:]]' <<<"$listening"; then
        warn "something already listens on port 80 or 443; standalone mode needs both"
    fi
}

ask_questions() {
    heading "How should ferroping run?"
    ask_choice "Mode:" 1 \
        "1=Behind a reverse proxy (Caddy, nginx, ...)" \
        "2=Standalone: ferroping serves HTTPS itself (Let's Encrypt)"
    case $ANSWER in
        1) MODE=proxy ;;
        2) MODE=standalone ;;
    esac

    while true; do
        ask "Public domain name (e.g. ping.example.com)"
        DOMAIN=$(normalize_domain "$ANSWER") && break
        say "That is not a valid domain name: type only the host, like ping.example.com."
    done

    if [[ $MODE == standalone ]]; then
        while true; do
            ask "Email for Let's Encrypt (expiry notices)"
            [[ $ANSWER == ?*@?*.?* && $ANSWER != *[[:space:]]* ]] && break
            say "That does not look like an email address."
        done
        EMAIL=$ANSWER
    fi

    ask "Time zone for alerts and the dashboard" "$(host_timezone)"
    TIMEZONE=$ANSWER
}

# confirm_replace_compose: asks before replacing an existing docker-compose.yml;
# declining ends the script with nothing changed.
confirm_replace_compose() {
    [[ -e docker-compose.yml ]] || return 0
    if ask_yes_no "docker-compose.yml already exists here. Replace it (the old one is kept as docker-compose.yml.bak)?" n; then
        cp -p docker-compose.yml docker-compose.yml.bak
        return 0
    fi
    say "OK, nothing changed."
    exit 0
}

write_files() {
    if write_env; then
        say "Wrote .env with a new admin password and API key (mode 600)."
    else
        say "Kept the existing .env (its passwords stay as they are)."
    fi
    render_compose | write_file docker-compose.yml
    say "Wrote docker-compose.yml."
}

main() {
    image_tag
    check_preconditions
    ask_questions
    [[ $MODE == standalone ]] && ports_in_use_warning
    confirm_replace_compose
    write_files

    if ask_yes_no "Start ferroping now?" y; then
        die "starting is not implemented yet"
    fi
    say "When you are ready: docker compose up -d"
}

main "$@"
