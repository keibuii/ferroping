# shellcheck shell=bash
# Upgrade mode: when a ferroping container already exists, setup.sh offers to move
# that install to the kit's version instead of installing a second one.
#
# Only Compose installs are upgraded: the script edits the image tag in their Compose
# file, after a backup, then pulls and restarts. A container started with `docker run`
# is left alone, with instructions to move it to Compose.

CHANGELOG_URL=https://github.com/keibuii/ferroping/blob/main/CHANGELOG.md

# The image line of a Compose file: any case, optional quotes. Groups: 1 = everything
# before the tag, 2 = the tag, 3 = the closing quote and trailing spaces.
IMAGE_LINE_RE='^([[:space:]]*image:[[:space:]]*["'"'"']?ghcr\.io/keibuii/ferroping:)([^"'"'"'[:space:]]+)(["'"'"']?[[:space:]]*)$'

# label_value JSON KEY: the value of KEY in a flat JSON object of strings.
label_value() {
    local json=$1 key=$2
    [[ $json =~ \"${key//./\\.}\":\"([^\"]*)\" ]] || return 1
    printf '%s' "${BASH_REMATCH[1]}"
}

# image_tag_in FILE: the ferroping image tag in FILE; fails unless exactly one line
# names the image.
image_tag_in() {
    local line tag='' count=0
    shopt -s nocasematch
    while IFS= read -r line || [[ -n $line ]]; do
        if [[ $line =~ $IMAGE_LINE_RE ]]; then
            tag=${BASH_REMATCH[2]}
            count=$((count + 1))
        fi
    done <"$1"
    shopt -u nocasematch
    ((count == 1)) || return 1
    printf '%s' "$tag"
}

# set_image_tag FILE TAG: rewrite FILE with TAG on its image line, nothing else changed.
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
    printf '%s' "$out" | write_file "$file"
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
    say "A ferroping container exists, but it was not started with Docker Compose"
    say "(probably with docker run). This kit only manages Compose installs."
    say ""
    say "To move it to Compose, keeping its data:"
    say "  docker exec ferroping /ferroping backup /data/backup.db   # a backup first"
    say "  docker rm -f ferroping                                     # the data stays in its volume"
    say "  ./setup.sh                                                 # reuses the ferroping-data volume"
    say ""
    say "If your volume has another name, back it up and copy its contents into a volume"
    say "named ferroping-data first."
    exit 1
}

stop_unparseable() {
    say "ferroping runs from $1, but its Compose file does not have exactly one"
    say "'image: ghcr.io/keibuii/ferroping:<tag>' line, so this kit will not edit it."
    say "To upgrade by hand, in $2:"
    say "  docker compose exec ferroping /ferroping backup /data/backup.db"
    say "  # change the image tag to $IMAGE_TAG in $1"
    say "  docker compose pull && docker compose up -d"
    exit 1
}

# upgrade_check: called when a ferroping container exists. Returns 0 to go on with the
# normal setup questions; otherwise it does the upgrade (or refuses) and exits.
upgrade_check() {
    local labels dir file installed cmp
    labels=$(container_labels ferroping) || return 0
    dir=$(label_value "$labels" com.docker.compose.project.working_dir) || stop_docker_run_install
    file=$(label_value "$labels" com.docker.compose.project.config_files) || stop_docker_run_install
    file=${file%%,*}
    if [[ ! -r $file ]] || ! installed=$(image_tag_in "$file"); then
        stop_unparseable "$file" "$dir"
    fi

    heading "ferroping is already installed"
    say "Install: $dir (image tag $installed)"
    cmp=$(tag_cmp "$IMAGE_TAG" "$installed")
    # Same minor version but a different tag (e.g. pinned to 0.5.1): move it to the
    # kit's tag, which follows the newest 0.5.x.
    [[ $cmp == same && $installed != "$IMAGE_TAG" ]] && cmp=newer

    case $cmp in
        older)
            die "this kit installs $IMAGE_TAG, older than the installed $installed: downgrades are not supported (database migrations only go forward)"
            ;;
        newer)
            say "What changed: $CHANGELOG_URL"
            say "Read it first: a minor release before 1.0 can change defaults."
            if ask_yes_no "Upgrade ferroping at $dir from $installed to $IMAGE_TAG?" y; then
                do_upgrade "$dir" "$file" "$installed"
                exit 0
            fi
            say "OK, nothing changed."
            exit 0
            ;;
        same)
            if ask_yes_no "Pull the latest $installed patch release and restart?" y; then
                heading "Updating"
                docker_pull_up "$dir"
                wait_after_upgrade "$dir" "" ""
                say "Done: ferroping runs the latest $installed release."
                exit 0
            fi
            if [[ $(cd "$dir" && pwd -P) == $(pwd -P) ]] &&
                ask_yes_no "Change the setup (answer the questions again)?" n; then
                return 0
            fi
            say "OK, nothing changed."
            exit 0
            ;;
    esac
}

docker_pull_up() {
    docker compose --project-directory "$1" pull || die "docker compose pull failed"
    compose_up "$1" || die "docker compose up failed"
}

# do_upgrade DIR FILE OLD_TAG
do_upgrade() {
    local dir=$1 file=$2 old=$3 backup
    backup=/data/backup-before-$IMAGE_TAG-${SETUP_NOW:-$(date +%Y%m%d-%H%M%S)}.db

    heading "Upgrading $old → $IMAGE_TAG"
    say "Backing up the database to $backup (inside the ferroping-data volume)..."
    docker compose --project-directory "$dir" exec -T ferroping /ferroping backup "$backup" ||
        die "the backup failed, so nothing was changed"

    cp -p "$file" "$file.bak-$old"
    set_image_tag "$file" "$IMAGE_TAG"
    say "Set the image tag to $IMAGE_TAG in $file (the old file is $file.bak-$old)."

    docker_pull_up "$dir"
    wait_after_upgrade "$dir" "$file.bak-$old" "$backup"
    say "Done: ferroping $old → $IMAGE_TAG."
    say "The backup $backup stays in the volume; delete it once all is well:"
    say "  docker compose exec ferroping rm $backup"
}

# wait_after_upgrade DIR OLD_COMPOSE BACKUP: a migration can take minutes, so wait up
# to 15 minutes; on failure print the rollback steps (never run them).
wait_after_upgrade() {
    local dir=$1 old_compose=$2 backup=$3
    printf 'Waiting for the health check (a database migration can take minutes)'
    if wait_healthy ferroping 900; then
        echo " healthy."
        return 0
    fi
    echo
    compose_logs_tail "$dir" || true
    say ""
    say "ferroping did not become healthy. Follow it with: docker compose logs -f (in $dir)"
    if [[ -n $old_compose ]]; then
        say "To go back to the old version (see \"Backup & restore\" in the README):"
        say "  1. docker compose down                      (in $dir)"
        say "  2. mv $old_compose ${old_compose%.bak-*}"
        say "  3. docker run --rm -v ferroping-data:/data alpine sh -c \\"
        say "       'cp $backup /data/ferroping.db && rm -f /data/ferroping.db-wal /data/ferroping.db-shm'"
        say "  4. docker compose up -d"
    fi
    exit 1
}
