#!/bin/sh
# Print the release notes for a version: its section of CHANGELOG.md.
#
#   .github/scripts/release-notes.sh <version> [CHANGELOG.md]
#
# For 0.1.1 it prints what is under "## [0.1.1] - <date>", up to the next
# "## [" heading, without the heading itself (the Release has its own title).
# A pre-release (0.1.1-rc.1) without a section of its own gets the
# "## [Unreleased]" section. Exits 1, saying why, when there is no section or
# it is empty: a final release must not ship without its changelog entry.
set -eu

version=$1
changelog=${2:-CHANGELOG.md}

section() {
    # $1: the text between the brackets of the heading.
    awk -v want="$1" '
        index($0, "## [" want "]") == 1 { found = 1; next }
        found && index($0, "## [") == 1 { exit }
        found { print }
    ' "$changelog"
}

trim() {
    # Drop leading and trailing blank lines.
    awk 'NF { started = 1 } started { lines[++n] = $0 } END { while (n > 0 && lines[n] == "") n--; for (i = 1; i <= n; i++) print lines[i] }'
}

notes=$(section "$version" | trim)
if [ -z "$notes" ]; then
    case "$version" in
        *-*) notes=$(section "Unreleased" | trim) ;;
    esac
fi
if [ -z "$notes" ]; then
    echo "error: $changelog has no non-empty section for $version" >&2
    exit 1
fi
printf '%s\n' "$notes"
