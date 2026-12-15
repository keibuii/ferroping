# shellcheck shell=bash
# Upgrade mode: when a ferroping container already exists, setup.sh offers to move
# that install to the kit's version instead of installing a second one.
#
# Only Compose installs are upgraded: the script edits the image tag in their Compose
# file, after a backup, then pulls and restarts. Every Compose command uses the
# install's own project name and files (from the container's labels), so an install
# made by hand (from examples/, with -f or -p) is driven exactly as it was started.
# A container started with `docker run` is left alone, with instructions.

CHANGELOG_URL=https://github.com/keibuii/ferroping/blob/main/CHANGELOG.md

# The image line of a Compose file: any case, optional quotes. Groups: 1 = everything
# before the tag, 2 = the tag, 3 = the closing quote and trailing spaces.
IMAGE_LINE_RE='^([[:space:]]*image:[[:space:]]*["'"'"']?ghcr\.io/keibuii/ferroping:)([^"'"'"'[:space:]]+)(["'"'"']?[[:space:]]*)$'

# Set by upgrade_check for the install found.
INSTALL_NAME='' INSTALL_DIR='' INSTALL_SERVICE='' INSTALL_FILE='' INSTALL_TAG=''
COMPOSE_ARGS=()

# label_value JSON KEY: the value of KEY in a flat JSON object of strings.
label_value() {
    local json=$1 key=$2
    [[ $json =~ \"${key//./\\.}\":\"([^\"]*)\" ]] || return 1
    printf '%s' "${BASH_REMATCH[1]}"
}

# image_lines FILE: how many lines of FILE name the ferroping image; prints the tag of
# the last one.
image_lines() {
    local line tag='' count=0
    shopt -s nocasematch
    while IFS= read -r line || [[ -n $line ]]; do
        if [[ $line =~ $IMAGE_LINE_RE ]]; then
            tag=${BASH_REMATCH[2]}
            count=$((count + 1))
        fi
    done <"$1"
    shopt -u nocasematch
    printf '%s %s' "$count" "$tag"
}

# set_image_tag FILE TAG: TAG on FILE's image line, nothing else changed. The file is
# rewritten in place, so its mode and owner stay (it may hold a password inline);
# the caller has made a .bak copy first.
set_image_tag() {
    local file=$1 tag=$2 line out=''
    shopt -s nocasematch
    while IFS= read -r line || [[ -n $line ]]; do
        if [[ $line =~ $IMAGE_LINE_RE ]]; then
            line=${BASH_REMATCH[1]}$tag${BASH_REMATCH[3]}
        fi
        out+=$line$'\n'
    done <"$file"
    shopt -u nocasematch
    printf '%s' "$out" >"$file"
}

# valid_tag TAG: a version tag (0.5, 0.5.1, 0.5.0-rc.1) or "latest". minor_of and
# tag_cmp only see tags that pass: their bash arithmetic would run a command
# hidden in a tag like x[$(cmd)].1.
valid_tag() {
    [[ $1 =~ ^(latest|[0-9]+\.[0-9]+(\.[0-9]+)?(-[0-9A-Za-z.]+)?)$ ]]
}

# minor_of TAG: "X.Y" of a version tag (0.5, 0.5.1, 0.5.0-rc.1); "latest" stays.
minor_of() {
    local t=${1%%-*}
    [[ $t == latest ]] && { echo latest; return; }
    local major=${t%%.*} rest=${t#*.}
    echo "$major.${rest%%.*}"
}

# tag_cmp A B: is A older, the same or newer than B, comparing X.Y ("latest" is newest).
tag_cmp() {
    local a b
    a=$(minor_of "$1")
    b=$(minor_of "$2")
    if [[ $a == "$b" ]]; then echo same; return; fi
    [[ $a == latest ]] && { echo newer; return; }
    [[ $b == latest ]] && { echo older; return; }
    local a1=${a%%.*} a2=${a#*.} b1=${b%%.*} b2=${b#*.}
    if ((a1 < b1 || (a1 == b1 && a2 < b2))); then echo older; else echo newer; fi
}

stop_docker_run_install() {
    say "A ferroping container ($INSTALL_NAME) exists, but it was not started with Docker"
    say "Compose (probably with docker run). This kit only manages Compose installs."
    say ""
    say "To move it to Compose, keeping its data:"
    say "  docker exec $INSTALL_NAME /ferroping backup /data/backup.db   # a backup first"
    say "  docker rm -f $INSTALL_NAME                                     # the data stays in its volume"
    say "  ./setup.sh                                                 # reuses the ferroping-data volume"
    say ""
    say "If your volume has another name, back it up and copy its contents into a volume"
    say "named ferroping-data first."
    exit 1
}

stop_unparseable() {
    say "ferroping runs from $INSTALL_DIR, but its Compose files do not have exactly one"
    say "'image: ghcr.io/keibuii/ferroping:<tag>' line, so this kit will not edit them."
    say "To upgrade by hand, in $INSTALL_DIR:"
    say "  docker compose exec $INSTALL_SERVICE /ferroping backup /data/backup.db"
    say "  # change the image tag to $IMAGE_TAG"
    say "  docker compose pull && docker compose up -d"
    exit 1
}

# find_install: fill INSTALL_* and COMPOSE_ARGS from the running install's labels.
# Fails when there is no ferroping container at all.
find_install() {
    local labels project files file count tag found=0 total=0
    INSTALL_NAME=ferroping
    if ! labels=$(container_labels ferroping); then
        INSTALL_NAME=$(find_ferroping_container)
        [[ -n $INSTALL_NAME ]] || return 1
        labels=$(container_labels "$INSTALL_NAME") || return 1
    fi
    INSTALL_DIR=$(label_value "$labels" com.docker.compose.project.working_dir) || stop_docker_run_install
    files=$(label_value "$labels" com.docker.compose.project.config_files) || stop_docker_run_install
    project=$(label_value "$labels" com.docker.compose.project) || stop_docker_run_install
    INSTALL_SERVICE=$(label_value "$labels" com.docker.compose.service) || INSTALL_SERVICE=ferroping

    COMPOSE_ARGS=(-p "$project")
    IFS=, read -ra files <<<"$files"
    for file in "${files[@]}"; do
        COMPOSE_ARGS+=(-f "$file")
        [[ -r $file ]] || stop_unparseable
        read -r count tag <<<"$(image_lines "$file")"
        total=$((total + count))
        if ((count == 1)); then
            INSTALL_FILE=$file
            INSTALL_TAG=$tag
            found=1
        fi
    done
    COMPOSE_ARGS+=(--project-directory "$INSTALL_DIR")
    ((found == 1 && total == 1)) || stop_unparseable
    valid_tag "$INSTALL_TAG" ||
        die "the image tag '$INSTALL_TAG' in $INSTALL_FILE is not a version tag (like 0.5 or 0.5.1): set one there, or upgrade by hand"
}

# upgrade_check: returns 0 to go on with the normal setup questions; otherwise it does
# the upgrade (or refuses) and exits.
upgrade_check() {
    local cmp prompt
    find_install || return 0

    heading "ferroping is already installed"
    say "Install: $INSTALL_DIR (container $INSTALL_NAME, image tag $INSTALL_TAG)"
    cmp=$(tag_cmp "$IMAGE_TAG" "$INSTALL_TAG")
    prompt="Upgrade ferroping at $INSTALL_DIR from $INSTALL_TAG to $IMAGE_TAG?"
    if [[ $INSTALL_TAG == latest && $IMAGE_TAG != latest ]]; then
        # "latest" moves by itself; pinning it to the kit's tag is not a downgrade.
        say "It runs the moving 'latest' tag. Pinning it to $IMAGE_TAG makes later upgrades deliberate."
        cmp=newer
        prompt="Pin ferroping at $INSTALL_DIR to $IMAGE_TAG (after a backup)?"
    elif [[ $cmp == same && $INSTALL_TAG != "$IMAGE_TAG" ]]; then
        # Same minor version but a different tag (e.g. pinned to 0.5.1): move it to
        # the kit's tag, which follows the newest 0.5.x.
        cmp=newer
    fi

    case $cmp in
        older)
            die "this kit installs $IMAGE_TAG, older than the installed $INSTALL_TAG: downgrades are not supported (database migrations only go forward)"
            ;;
        newer)
            say "What changed: $CHANGELOG_URL"
            say "Read it first: a minor release before 1.0 can change defaults."
            # update.sh has already asked (FERROPING_UPGRADE_YES=1).
            if [[ ${FERROPING_UPGRADE_YES:-} == 1 ]] || ask_yes_no "$prompt" y; then
                do_upgrade
                exit 0
            fi
            say "OK, nothing changed."
            exit 0
            ;;
        same)
            if ask_yes_no "Pull the latest $INSTALL_TAG patch release and restart?" y; then
                heading "Updating"
                pull_and_up
                wait_after_upgrade "" ""
                say "Done: ferroping runs the latest $INSTALL_TAG release."
                exit 0
            fi
            if [[ $(cd "$INSTALL_DIR" && pwd -P) == $(pwd -P) ]] &&
                ask_yes_no "Change the setup (answer the questions again)?" n; then
                return 0
            fi
            say "OK, nothing changed."
            exit 0
            ;;
    esac
}

pull_and_up() {
    docker compose "${COMPOSE_ARGS[@]}" pull || die "docker compose pull failed"
    compose_up "${COMPOSE_ARGS[@]}" || die "docker compose up failed"
}

do_upgrade() {
    local old=$INSTALL_TAG backup
    backup=/data/backup-before-$IMAGE_TAG-${SETUP_NOW:-$(date +%Y%m%d-%H%M%S)}.db

    heading "Upgrading $old → $IMAGE_TAG"
    say "Backing up the database to $backup (inside the data volume)..."
    docker compose "${COMPOSE_ARGS[@]}" exec -T "$INSTALL_SERVICE" /ferroping backup "$backup" ||
        die "the backup failed, so nothing was changed"

    cp -p "$INSTALL_FILE" "$INSTALL_FILE.bak-$old"
    set_image_tag "$INSTALL_FILE" "$IMAGE_TAG"
    say "Set the image tag to $IMAGE_TAG in $INSTALL_FILE (the old file is $INSTALL_FILE.bak-$old)."

    pull_and_up
    wait_after_upgrade "$INSTALL_FILE.bak-$old" "$backup"
    say "Done: ferroping $old → $IMAGE_TAG."
    say "The backup $backup stays in the data volume; delete it once all is well."
}

# wait_after_upgrade OLD_COMPOSE BACKUP: a migration can take minutes, so wait up to
# 15 minutes; on failure print the rollback steps (never run them).
wait_after_upgrade() {
    local old_compose=$1 backup=$2
    printf 'Waiting for the health check (a database migration can take minutes)'
    if wait_healthy "$INSTALL_NAME" 900; then
        echo " healthy."
        return 0
    fi
    echo
    compose_logs_tail "${COMPOSE_ARGS[@]}" || true
    say ""
    say "ferroping did not become healthy. Follow it with: docker compose logs -f (in $INSTALL_DIR)"
    if [[ -n $old_compose ]]; then
        say "To go back to the old version (see \"Backup & restore\" in the README):"
        say "  1. docker compose down                      (in $INSTALL_DIR)"
        say "  2. mv $old_compose ${old_compose%.bak-*}"
        say "  3. docker run --rm -v ferroping-data:/data alpine sh -c \\"
        say "       'cp $backup /data/ferroping.db && rm -f /data/ferroping.db-wal /data/ferroping.db-shm'"
        say "     (use your data volume's name if it is not ferroping-data)"
        say "  4. docker compose up -d"
    fi
    exit 1
}
