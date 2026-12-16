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
# shellcheck source=deploy/lib/upgrade.sh
. "$SCRIPT_DIR/lib/upgrade.sh"

MODE='' DOMAIN='' EMAIL='' TIMEZONE='' IMAGE_TAG='' VOLUME_EXTERNAL=0
# Proxy mode only. PROXY: caddy|nginx|other. PROXY_WHERE: docker|host (where its
# traffic comes from; a Docker proxy with host networking counts as host).
PROXY='' PROXY_IN_DOCKER=0 PROXY_WHERE='' PROXY_CONTAINER=''
NETWORK='' NETWORK_NEW=0 PUBLISH_PORT=0 TRUSTED='' UPSTREAM=''
NEW_NETWORK=ferroping-net
ENV_NEW=0

image_tag() {
    # Split so the release job's substitution never rewrites this comparison.
    if [[ $FERROPING_IMAGE_TAG == "__IMAGE""_TAG__" ]]; then
        warn "the image tag is not stamped (running from a git checkout?): using 'latest'"
        IMAGE_TAG=latest
    else
        IMAGE_TAG=$FERROPING_IMAGE_TAG
    fi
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

# valid_timezone NAME: an IANA zone name; checked against the host's zoneinfo when it
# has one (ferroping rejects an unknown zone at startup, which setup would only see as
# a failed health check).
valid_timezone() {
    [[ $1 =~ ^[A-Za-z0-9_+-]+(/[A-Za-z0-9_+-]+)*$ ]] || return 1
    [[ -d /usr/share/zoneinfo ]] || return 0
    [[ -f /usr/share/zoneinfo/$1 ]]
}

ports_in_use_warning() {
    command -v ss >/dev/null 2>&1 || return 0
    local listening
    listening=$(ss -ltnH 2>/dev/null || true)
    if grep -Eq '[:.](80|443)[[:space:]]' <<<"$listening"; then
        warn "something already listens on port 80 or 443; standalone mode needs both"
    fi
}

# default_install_dir: where to install when the user just presses Enter. Inside the
# freshly extracted kit (ferroping-deploy-v...), suggest a lasting place instead:
# /opt/ferroping as root, ~/ferroping otherwise. Elsewhere, the current folder.
default_install_dir() {
    if [[ $(basename "$PWD") == ferroping-deploy-v* ]]; then
        if ((EUID == 0)); then echo /opt/ferroping; else echo "$HOME/ferroping"; fi
    else
        echo "$PWD"
    fi
}

# choose_install_dir: ask where the install lives, copy the kit there (so ./update.sh
# and ./setup.sh are at hand later) and move into it.
choose_install_dir() {
    local dir default
    default=$(default_install_dir)
    heading "Where should the install live?"
    say "This folder will hold .env (the secrets), docker-compose.yml and this kit."
    say "The data itself lives in the Docker volume ferroping-data."
    ask "Install folder" "${default/#$HOME/\~}"
    dir=${ANSWER/#\~/$HOME}
    mkdir -p "$dir" || die "cannot create $dir"
    dir=$(cd "$dir" && pwd -P)
    # Compose reads .env as the user running it: an install made with sudo has a
    # root-only .env, so it must be changed with sudo too.
    if [[ -e $dir/.env && ! -r $dir/.env ]]; then
        die "this install was made with sudo ($dir/.env is root's): run sudo ./setup.sh"
    fi
    if [[ $dir != "$(cd "$SCRIPT_DIR" && pwd -P)" ]]; then
        local f
        for f in setup.sh update.sh README.md lib; do
            [[ -e $SCRIPT_DIR/$f ]] && cp -R "$SCRIPT_DIR/$f" "$dir/"
        done
    fi
    cd "$dir"
    say "Installing into $dir"
}

ask_questions() {
    choose_install_dir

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

    [[ $MODE == proxy ]] && ask_proxy

    if [[ $MODE == standalone ]]; then
        while true; do
            ask "Email for Let's Encrypt (expiry notices)"
            [[ $ANSWER == ?*@?*.?* && $ANSWER != *[[:space:]\"\$\\]* ]] && break
            say "That does not look like an email address."
        done
        EMAIL=$ANSWER
    fi

    while true; do
        ask "Time zone for alerts and the dashboard" "$(host_timezone)"
        valid_timezone "$ANSWER" && break
        say "That is an unknown time zone: use a name like Asia/Ho_Chi_Minh, Europe/Berlin or UTC."
    done
    TIMEZONE=$ANSWER
}

# join_words WORDS...: the words joined with commas.
join_words() {
    local IFS=,
    printf '%s' "$*"
}

ask_proxy() {
    heading "Your reverse proxy"
    ask_choice "Which proxy?" 1 "1=Caddy" "2=nginx" "3=Other"
    case $ANSWER in
        1) PROXY=caddy ;;
        2) PROXY=nginx ;;
        3) PROXY=other ;;
    esac
    ask_choice "Where does it run?" 1 "1=In Docker" "2=On this host (installed with apt, systemd, ...)"
    if [[ $ANSWER == 1 ]]; then
        PROXY_IN_DOCKER=1
        PROXY_WHERE=docker
        [[ $PROXY != other ]] && PROXY_CONTAINER=$(find_proxy_container "$PROXY")
        if [[ -n $PROXY_CONTAINER && $(container_network_mode "$PROXY_CONTAINER" 2>/dev/null) == host ]]; then
            say "Your $PROXY container ($PROXY_CONTAINER) uses host networking: it reaches ferroping on 127.0.0.1:7464."
            PROXY_WHERE=host
        fi
    else
        PROXY_WHERE=host
    fi

    if [[ $PROXY_WHERE == host ]]; then
        # The proxy connects to the published port on 127.0.0.1; Docker forwards it
        # from the network's gateway, so that is the address to trust.
        NETWORK=$NEW_NETWORK
        ensure_network "$NETWORK"
        PUBLISH_PORT=1
        TRUSTED=$(network_gateway "$NETWORK") || die "cannot read the gateway of network $NETWORK"
        UPSTREAM=127.0.0.1:7464
    else
        ask_network
        UPSTREAM=ferroping:7464
    fi
}

# ask_network: pick the Docker network ferroping shares with the proxy.
ask_network() {
    local names=() proxy_nets='' default=n options=() member_list=() i name subnets members marker
    local new_exists=0
    mapfile -t names < <(list_networks)
    [[ -n $PROXY_CONTAINER ]] && proxy_nets=" $(container_networks "$PROXY_CONTAINER" 2>/dev/null || true) "
    for i in "${!names[@]}"; do
        name=${names[$i]}
        subnets=$(network_subnets "$name" 2>/dev/null || true)
        members=$(network_containers "$name" 2>/dev/null || true)
        marker=''
        [[ $name == "$NEW_NETWORK" ]] && new_exists=$((i + 1))
        if [[ $proxy_nets == *" $name "* ]]; then
            marker=' (your proxy is here)'
            [[ $default == n ]] && default=$((i + 1))
        fi
        read -ra member_list <<<"$members"
        [[ ${#member_list[@]} -gt 0 ]] && members="  (containers: $(join_words "${member_list[@]}"))"
        options+=("$((i + 1))=$name  ${subnets% }$members$marker")
    done
    # A run before this one made the network: offer it, not its creation again.
    if ((new_exists)); then
        [[ $default == n ]] && default=$new_exists
    else
        options+=("n=Create a new network \"$NEW_NETWORK\" (attach your proxy to it afterwards)")
    fi

    heading "Docker network"
    say "ferroping and your proxy must share a Docker network."
    ask_choice "Which network?" "$default" "${options[@]}"
    if [[ $ANSWER == n ]]; then
        NETWORK=$NEW_NETWORK
        NETWORK_NEW=1
        ensure_network "$NETWORK"
    else
        NETWORK=${names[$((ANSWER - 1))]}
        warn "every container on this network can set X-Forwarded-For (the client IP ferroping records and rate-limits by); keep only your proxy and ferroping on it if you can"
    fi
    # shellcheck disable=SC2046 # split the subnets into words on purpose
    TRUSTED=$(join_words $(network_subnets "$NETWORK"))
    [[ -n $TRUSTED ]] || die "cannot read the subnet of network $NETWORK"
}

# check_volume: reuse an existing ferroping-data volume, never replace it.
check_volume() {
    local project
    project=$(volume_compose_project ferroping-data) || return 0
    say "Found volume ferroping-data, it will be reused with its data."
    # Not created by Compose (e.g. by docker run): declare it external, so Compose
    # uses it without a warning.
    [[ -z $project ]] && VOLUME_EXTERNAL=1
    return 0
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
        ENV_NEW=1
        say "Wrote .env with a new admin password, API key and metrics token (mode 600)."
    else
        say "Kept the existing .env (its passwords stay as they are)."
        if [[ $MODE == standalone ]] && add_metrics_token; then
            say "Added a metrics token to .env: /metrics needs it in standalone mode."
        fi
    fi
    render_compose | write_file docker-compose.yml
    say "Wrote docker-compose.yml."
    if [[ $MODE == proxy ]]; then
        render_proxy_config | write_file proxy-config.txt
        say "Wrote proxy-config.txt."
    fi
}

print_proxy_config() {
    [[ $MODE == proxy ]] || return 0
    heading "Configure your proxy (also saved in proxy-config.txt)"
    echo
    cat proxy-config.txt
}

start_and_wait() {
    heading "Starting ferroping"
    compose_up --project-directory "$PWD" || die "docker compose up failed"
    printf 'Waiting for the health check'
    if ! wait_healthy ferroping 120; then
        echo
        compose_logs_tail --project-directory "$PWD" || true
        die "ferroping did not become healthy within 120 s: see the log above, or run docker compose logs -f"
    fi
    echo " healthy."
}

print_summary() {
    heading "ferroping is running"
    if [[ $ENV_NEW == 1 ]]; then
        say "Admin password: $(sed -n 's/^FERROPING_ADMIN_PASSWORD=//p' .env)"
        say "(shown once; it is kept in .env, with the API key)"
    else
        say "The admin password is in .env (FERROPING_ADMIN_PASSWORD)."
    fi
    print_proxy_config
    heading "Check it"
    say "  curl -I https://$DOMAIN/livez        # 200 once DNS (and your proxy) point here"
    say "  Open https://$DOMAIN, log in, create a check, then send a test ping:"
    say "  curl -fsS https://$DOMAIN/ping/<ping-key>"
    local sudo=''
    ((EUID == 0)) && sudo='sudo '
    heading "Later"
    say "  Updates:         cd $PWD && ${sudo}./update.sh"
    say "                   (patch releases: a new image; new versions: the new kit, after asking)"
    say "  Backups:         back up the ferroping-data volume, including secret.key:"
    say "                   docker compose exec ferroping /ferroping backup /data/backup.db"
    if [[ $MODE == standalone ]]; then
        say "  Metrics:         /metrics needs FERROPING_METRICS_TOKEN from .env as a bearer token:"
        say "                   curl -H \"Authorization: Bearer \$TOKEN\" https://$DOMAIN/metrics"
    fi
}

main() {
    image_tag
    require_docker
    upgrade_check
    ask_questions
    [[ $MODE == standalone ]] && ports_in_use_warning
    confirm_replace_compose
    check_volume
    write_files

    if ! ask_yes_no "Start ferroping now?" y; then
        say "When you are ready: docker compose up -d"
        print_proxy_config
        return 0
    fi
    start_and_wait
    print_summary
}

main "$@"
