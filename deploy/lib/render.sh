# shellcheck shell=bash
# The files setup.sh writes: .env, docker-compose.yml.
#
# render_* functions print to stdout and read the answers from globals set by
# setup.sh: MODE (standalone|proxy), DOMAIN, EMAIL, TIMEZONE, IMAGE_TAG,
# VOLUME_EXTERNAL (0|1), and for MODE=proxy: NETWORK, PUBLISH_PORT (0|1), TRUSTED.

# write_file PATH [MODE]: stdin to PATH through a temp file in the same directory, so
# an interrupted run never leaves a half-written file.
write_file() {
    local path=$1 perm=${2:-644} tmp
    tmp=$(mktemp "$(dirname "$path")/.setup.XXXXXX")
    cat >"$tmp"
    chmod "$perm" "$tmp"
    mv -f "$tmp" "$path"
}

# random_hex BYTES: a random hex string, 2*BYTES characters long.
random_hex() {
    if command -v openssl >/dev/null 2>&1; then
        openssl rand -hex "$1"
    else
        od -An -tx1 -N "$1" /dev/urandom | tr -d ' \n'
        echo
    fi
}

# write_env: create .env with fresh secrets; returns 1 (and writes nothing) when a
# .env already exists, because it holds the passwords in use.
write_env() {
    [[ -e .env ]] && return 1
    {
        echo "# ferroping secrets, written by setup.sh. Keep this file private."
        echo "FERROPING_ADMIN_PASSWORD=$(random_hex 16)"
        echo "FERROPING_API_KEY=$(random_hex 32)"
    } | write_file .env 600
}

render_compose() {
    cat <<EOF_YAML
# Written by ferroping's setup.sh. Run ./setup.sh again to change it.
name: ferroping

services:
  ferroping:
    image: ghcr.io/keibuii/ferroping:${IMAGE_TAG}
    container_name: ferroping
    restart: unless-stopped
EOF_YAML
    if [[ $MODE == standalone ]]; then
        cat <<'EOF_YAML'
    ports:
      - "443:8443"
      - "80:8080"
EOF_YAML
    else
        if [[ $PUBLISH_PORT == 1 ]]; then
            cat <<'EOF_YAML'
    ports:
      - "127.0.0.1:7464:7464"
EOF_YAML
        fi
        printf '    networks:\n      - %s\n' "$NETWORK"
    fi
    cat <<EOF_YAML
    environment:
      FERROPING_BASE_URL: "https://${DOMAIN}"
      FERROPING_ADMIN_PASSWORD: "\${FERROPING_ADMIN_PASSWORD:?set FERROPING_ADMIN_PASSWORD}"
      FERROPING_API_KEY: "\${FERROPING_API_KEY:?set FERROPING_API_KEY}"
      FERROPING_NOTIFY_TIMEZONE: "${TIMEZONE}"
EOF_YAML
    if [[ $MODE == standalone ]]; then
        cat <<EOF_YAML
      FERROPING_LISTEN: "0.0.0.0:8443"
      FERROPING_HTTP_REDIRECT_LISTEN: "0.0.0.0:8080"
      FERROPING_ACME_DOMAINS: "${DOMAIN}"
      FERROPING_ACME_EMAIL: "${EMAIL}"
EOF_YAML
    else
        printf '      FERROPING_TRUSTED_PROXIES: "%s"\n' "$TRUSTED"
    fi
    cat <<'EOF_YAML'
    volumes:
      - ferroping-data:/data
    healthcheck:
      test: ["CMD", "/ferroping", "healthcheck"]
      interval: 30s
      timeout: 5s
    stop_grace_period: 30s
    logging:
      driver: json-file
      options:
        max-size: "10m"
        max-file: "3"
    # About 600 bytes per check plus the SQLite caches; 100k checks peaked at ~155 MB.
    mem_limit: 512m

EOF_YAML
    if [[ $MODE == proxy ]]; then
        printf 'networks:\n  %s:\n    external: true\n\n' "$NETWORK"
    fi
    printf 'volumes:\n  ferroping-data:\n    name: ferroping-data\n'
    if [[ $VOLUME_EXTERNAL == 1 ]]; then
        printf '    external: true\n'
    fi
}
