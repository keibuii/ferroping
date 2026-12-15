#!/usr/bin/env bash
# Checks that every golden docker-compose.yml in the deploy kit's tests is valid for
# Docker Compose (`docker compose config`), with dummy secrets. Needs a real docker.
set -euo pipefail

TESTS_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
failed=0 count=0
while IFS= read -r file; do
    # Only files the script generates (some cases keep a stand-in like "# old").
    grep -q '^name: ferroping$' "$file" || continue
    count=$((count + 1))
    if ! out=$(FERROPING_ADMIN_PASSWORD=x FERROPING_API_KEY=y docker compose -f "$file" config -q 2>&1); then
        echo "FAIL ${file#"$TESTS_DIR/"}"
        printf '  %s\n' "$out"
        failed=$((failed + 1))
    fi
done < <(find "$TESTS_DIR/cases" -path '*/expected/*' -name 'docker-compose.yml' | sort)
echo "$count compose files, $failed invalid"
((failed == 0))
