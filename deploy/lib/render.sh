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
        echo "FERROPING_METRICS_TOKEN=$(random_hex 32)"
    } | write_file .env 600
}

# add_metrics_token: an .env from an older kit has no metrics token; add one (an
# append keeps the file's mode and owner). Returns 1 when it was already there.
add_metrics_token() {
    grep -q '^FERROPING_METRICS_TOKEN=' .env && return 1
    echo "FERROPING_METRICS_TOKEN=$(random_hex 32)" >>.env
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
      # /metrics is reachable from the internet here: it needs this token.
      FERROPING_METRICS_TOKEN: "\${FERROPING_METRICS_TOKEN:?set FERROPING_METRICS_TOKEN}"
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

# render_proxy_config: the snippet for the user's proxy (MODE=proxy). Reads PROXY,
# PROXY_IN_DOCKER, PROXY_CONTAINER, NETWORK, NETWORK_NEW, UPSTREAM, DOMAIN.
render_proxy_config() {
    local container=${PROXY_CONTAINER:-<your-proxy-container>}
    if [[ $NETWORK_NEW == 1 ]]; then
        render_attach "$container"
    fi
    case $PROXY in
        caddy) render_caddy "$container" ;;
        nginx) render_nginx "$container" ;;
        other) render_other ;;
    esac
}

render_attach() {
    cat <<EOF_TXT
== First, attach your proxy to the Docker network $NETWORK ==

If your proxy runs with Docker Compose, add the network to its service:

    networks:
      - default        # keep the networks it already uses
      - $NETWORK

and declare it at the end of its Compose file:

    networks:
      $NETWORK:
        external: true

then run "docker compose up -d" in its folder. For a container started with
"docker run" instead (lost if the container is recreated):

    docker network connect $NETWORK $1

EOF_TXT
}

render_caddy() {
    cat <<EOF_TXT
== Caddy: add this site block to your Caddyfile ==

$DOMAIN {
	# Ping URLs hold secret keys: keep them out of the access log.
	@ping path /ping/*
	log_skip @ping
	log

	# /metrics is not for the public internet.
	@metrics path /metrics
	respond @metrics 403

	reverse_proxy $UPSTREAM
}

== Then check the config and reload Caddy ==

EOF_TXT
    if [[ $PROXY_IN_DOCKER == 1 ]]; then
        echo "docker exec $1 caddy validate --config /etc/caddy/Caddyfile"
        echo "docker exec $1 caddy reload --config /etc/caddy/Caddyfile"
    else
        echo "sudo caddy validate --config /etc/caddy/Caddyfile"
        echo "sudo systemctl reload caddy"
    fi
}

render_nginx() {
    # nginx variables ($host, ...) stay literal: only DOMAIN and UPSTREAM expand.
    cat <<EOF_TXT
== nginx: add this to your config (e.g. /etc/nginx/sites-available/ferroping) ==

upstream ferroping {
    server $UPSTREAM;
    keepalive 64;
}

server {
    listen 443 ssl;
    http2 on;
    server_name $DOMAIN;
    ssl_certificate     /etc/letsencrypt/live/$DOMAIN/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/$DOMAIN/privkey.pem;

    proxy_http_version 1.1;
    proxy_set_header Connection "";
    proxy_set_header Host \$host;
    # Overwrite, never append: ferroping trusts this header from the proxy.
    proxy_set_header X-Forwarded-For \$remote_addr;
    proxy_set_header X-Forwarded-Proto \$scheme;

    # Ping URLs hold secret keys: keep them out of the access log.
    location /ping/ {
        access_log off;
        client_max_body_size 1m;
        proxy_pass http://ferroping;
    }

    # /metrics is not for the public internet.
    location = /metrics {
        return 403;
    }

    location / {
        proxy_pass http://ferroping;
    }
}

server {
    listen 80;
    server_name $DOMAIN;
    return 308 https://\$host\$request_uri;
}

EOF_TXT
    if [[ $PROXY_IN_DOCKER == 1 ]]; then
        cat <<EOF_TXT
== Then point ssl_certificate at your certificate inside the container, check and reload nginx ==

docker exec $1 nginx -t && docker exec $1 nginx -s reload
EOF_TXT
    else
        cat <<EOF_TXT
== Then get a certificate (if you have none), check the config and reload nginx ==

sudo certbot certonly --nginx -d $DOMAIN
sudo nginx -t && sudo systemctl reload nginx
EOF_TXT
    fi
}

render_other() {
    cat <<EOF_TXT
== Your proxy: forward https://$DOMAIN to ferroping ==

Upstream: http://$UPSTREAM

- forward the Host header unchanged;
- set X-Forwarded-For to the client's address (overwrite it, never append to what
  the client sent: ferroping trusts this header from your proxy);
- set X-Forwarded-Proto to https;
- keep /ping/* requests out of the access log (the URLs hold secret keys);
- answer 403 for /metrics (it is not for the public internet).
EOF_TXT
}
