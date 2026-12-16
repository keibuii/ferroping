#!/usr/bin/env bash
# Decides which CI jobs a change needs, from the files changed between two commits.
#
#   .github/scripts/ci-changes.sh BASE [HEAD]
#
# Prints three lines for $GITHUB_OUTPUT (ci.yml's `changes` job):
#   code=true|false    Rust checks: fmt, clippy, tests, minimum Rust version
#   image=true|false   build the Docker image
#   deploy=true|false  deploy kit checks
#
# A file that no rule below knows counts as code, so a new kind of file is tested
# until somebody decides otherwise.
set -euo pipefail

base=${1:?usage: ci-changes.sh BASE [HEAD]}
head=${2:-HEAD}
code=false image=false deploy=false

# --no-renames: a moved file counts at its old and its new path.
files=$(git diff --name-only --no-renames "$base" "$head")
while IFS= read -r file; do
    case $file in
        "") ;;
        # CI itself: run everything.
        .github/workflows/ci.yml | .github/scripts/ci-changes.sh)
            code=true image=true deploy=true ;;
        deploy/* | .github/scripts/package-deploy-kit.sh) deploy=true ;;
        Dockerfile | Dockerfile.release | .dockerignore) image=true ;;
        Cargo.toml | Cargo.lock)
            code=true
            # A release only changes ferroping's own `version = "..."` line, which cannot
            # break the image. A dependency update always changes another line too (its
            # checksum in Cargo.lock), so it still builds the image. (Not `grep -q`: it
            # stops reading early, and pipefail could turn that into a failure.)
            if git diff -U0 "$base" "$head" -- "$file" \
                | grep -E '^[+-]' | grep -vE '^(\+\+\+|---) ' \
                | grep -vE '^[+-]version = "[^"]*"$' > /dev/null; then
                image=true
            fi ;;
        # Not examples/: tests read files there (tests/ops.rs, config_template.rs).
        examples/*) code=true ;;
        docs/* | bench/* | *.md | LICENSE-* | .gitignore | .gitattributes) ;;
        .github/*) ;;
        *) code=true ;;
    esac
done <<< "$files"

printf 'code=%s\nimage=%s\ndeploy=%s\n' "$code" "$image" "$deploy"
