#!/usr/bin/env bash
# ferroping deploy kit: updates this install to the newest release.
#
#   cd /path/to/your/install && ./update.sh      (with sudo if you installed with sudo)
#
# A patch release (same minor version, e.g. 0.5.1 → 0.5.2) only needs a new image:
# it pulls it and restarts. A new minor version (0.5 → 0.6) needs the new deploy kit:
# it downloads it from GitHub, checks its checksum, asks, replaces this kit's files
# and runs the new setup.sh, which backs up and upgrades the install.
set -euo pipefail

SCRIPT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=deploy/lib/ui.sh
. "$SCRIPT_DIR/lib/ui.sh"
# shellcheck source=deploy/lib/docker.sh
. "$SCRIPT_DIR/lib/docker.sh"
# shellcheck source=deploy/lib/render.sh
. "$SCRIPT_DIR/lib/render.sh"
# shellcheck source=deploy/lib/upgrade.sh
. "$SCRIPT_DIR/lib/upgrade.sh"
# shellcheck source=deploy/lib/release.sh
. "$SCRIPT_DIR/lib/release.sh"

# Used by upgrade.sh's messages; update.sh itself installs nothing.
IMAGE_TAG='' KIT_TMP=''

# check_env_readable: Compose reads .env as the user running it. An install made with
# sudo has a root-only .env, so every later command needs sudo too.
check_env_readable() {
    local env=$INSTALL_DIR/.env
    if [[ -e $env && ! -r $env ]]; then
        die "this install was made with sudo ($env is root's): run sudo ./update.sh"
    fi
}

# patch_update: same minor version: a new image is all it takes.
patch_update() {
    local latest=$1
    heading "Updating ferroping $INSTALL_TAG"
    pull_and_up
    wait_after_upgrade "" ""
    say "ferroping is on the newest $INSTALL_TAG release ($latest)."
}

# kit_update TAG: fetch the new kit, replace this kit's files, run its setup.sh.
kit_update() {
    local latest=$1 kit f
    say "New release: $latest (installed: $INSTALL_TAG)."
    say "What changed: $CHANGELOG_URL"
    say "Read it first: a minor release before 1.0 can change defaults."
    ask_yes_no "Download the $latest deploy kit and upgrade ferroping?" y || {
        say "OK, nothing changed."
        exit 0
    }
    KIT_TMP=$(mktemp -d)
    trap 'rm -rf "$KIT_TMP"' EXIT
    kit=$(fetch_kit "$latest" "$KIT_TMP")
    # rm, then copy: new files, so this running script keeps reading its old copy.
    for f in setup.sh update.sh README.md lib; do
        [[ -e $kit/$f ]] && { rm -rf "${SCRIPT_DIR:?}/$f"; cp -R "$kit/$f" "$SCRIPT_DIR/"; }
    done
    say "Updated the deploy kit in $SCRIPT_DIR to $latest."
    # The new setup.sh finds this install and upgrades it; the question was asked.
    FERROPING_UPGRADE_YES=1 bash "$SCRIPT_DIR/setup.sh" </dev/null
}

main() {
    local latest installed_minor cmp
    require_docker
    find_install || die "no ferroping install found: run ./setup.sh first"
    check_env_readable
    latest=$(latest_release_tag) || die "cannot reach GitHub to find the newest release"
    [[ $latest =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] ||
        die "unexpected release tag '$latest' from GitHub: nothing was changed"
    say "Install: $INSTALL_DIR (image tag $INSTALL_TAG), newest release: $latest"

    installed_minor=$(minor_of "$INSTALL_TAG")
    cmp=$(tag_cmp "${latest#v}" "$INSTALL_TAG")
    if [[ $cmp == same && $INSTALL_TAG == "$installed_minor" ]]; then
        patch_update "$latest"
    elif [[ $cmp == older && $INSTALL_TAG != latest ]]; then
        say "The installed $INSTALL_TAG is newer than the newest release: nothing to do."
    else
        kit_update "$latest"
    fi
}

main "$@"
