#!/usr/bin/env bash
# Checks that every golden docker-compose.yml in the deploy kit's tests is valid for
# Docker Compose (`docker compose config`), with dummy secrets. Needs a real docker.
#
# With CHECK_CONFIG_IMAGE set (CI does), it also runs that ferroping image's
# `check-config` with each file's environment, so the values themselves are checked
# (e.g. trusted_proxies takes networks, not bare addresses). Needs jq.
set -euo pipefail

TESTS_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
failed=0 count=0
while IFS= read -r file; do
    # Only files the script generates (some cases keep a stand-in like "# old").
    grep -q '^name: ferroping$' "$file" || continue
    count=$((count + 1))
    if ! out=$(FERROPING_ADMIN_PASSWORD=x FERROPING_API_KEY=y FERROPING_METRICS_TOKEN=z docker compose -f "$file" config -q 2>&1); then
        echo "FAIL ${file#"$TESTS_DIR/"}"
        printf '  %s\n' "$out"
        failed=$((failed + 1))
        continue
    fi
    if [[ -n ${CHECK_CONFIG_IMAGE:-} ]]; then
        env_file=$(mktemp)
        FERROPING_ADMIN_PASSWORD=x FERROPING_API_KEY=y FERROPING_METRICS_TOKEN=z docker compose -f "$file" config --format json |
            jq -r '.services.ferroping.environment | to_entries[] | "\(.key)=\(.value)"' >"$env_file"
        if ! out=$(docker run --rm --env-file "$env_file" "$CHECK_CONFIG_IMAGE" check-config 2>&1); then
            echo "FAIL ${file#"$TESTS_DIR/"} (check-config)"
            printf '  %s\n' "$out" | tail -5
            failed=$((failed + 1))
        fi
        rm -f "$env_file"
    fi
done < <(find "$TESTS_DIR/cases" -path '*/expected/*' -name 'docker-compose.yml' | sort)
echo "$count compose files, $failed invalid"
((failed == 0))
