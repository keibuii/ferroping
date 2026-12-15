#!/usr/bin/env bash
# Runs the deploy kit's test cases: each case runs the real setup.sh against a fake
# `docker`, feeds it answers on stdin, and checks what it wrote and printed.
#
#   deploy/tests/run.sh            run every case
#   deploy/tests/run.sh NAME...    run only these cases
#
# A case is a folder in deploy/tests/cases/ (see the format in the deploy-kit plan):
#   answers         stdin for setup.sh
#   scenario.sh     defines respond(); fake-docker calls it with docker's arguments
#   pre/            files copied into the working dir before the run (optional)
#   prepare.sh      run in the working dir after pre/ is copied (optional)
#   workdir         subdir of the working dir to run from (optional)
#   kit-tag         stamp setup.sh with this image tag (optional; default: unstamped)
#   kit-dir-name    run from inside a copy of the kit in <work>/<this name> (optional)
#   entry           the kit script to run (optional, default setup.sh; e.g. update.sh)
#   latest-tag      the newest release for the fake curl; a deploy kit for it is
#                   packaged with .github/scripts/package-deploy-kit.sh (optional)
#   bad-sums        serve a SHA256SUMS that does not match (optional)
#   offline         the fake curl fails every call (optional)
#   gh-mode         the fake gh's mode: ok or fail (optional; default: not logged in)
#   expected/       files that must match byte for byte afterwards (optional)
#   expect-exit     expected exit status (optional, default 0)
#   expect-output   fixed strings that must appear in the output (optional)
#   expect-absent   fixed strings that must not appear in the output (optional)
#   check.sh        extra assertions, run in the run dir; non-zero = fail (optional)
set -euo pipefail

TESTS_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
DEPLOY_DIR=$(dirname "$TESTS_DIR")

run_case() {
    local case_dir=$1 name tmp work run_dir kit code=0 failures=()
    name=$(basename "$case_dir")
    tmp=$(mktemp -d)
    work=$tmp/work
    mkdir -p "$work" "$tmp/bin"
    ln -s "$TESTS_DIR/fake-docker" "$tmp/bin/docker"
    ln -s "$TESTS_DIR/fake-curl" "$tmp/bin/curl"
    ln -s "$TESTS_DIR/fake-gh" "$tmp/bin/gh"
    local gh_mode=''
    [[ -f $case_dir/gh-mode ]] && gh_mode=$(cat "$case_dir/gh-mode")
    local latest='' offline=''
    [[ -f $case_dir/offline ]] && offline=1
    if [[ -f $case_dir/latest-tag ]]; then
        latest=$(cat "$case_dir/latest-tag")
        mkdir -p "$tmp/release"
        "$DEPLOY_DIR/../.github/scripts/package-deploy-kit.sh" "$latest" "$tmp/release" >/dev/null
        (
            cd "$tmp/release"
            if command -v sha256sum >/dev/null; then sha256sum ./*.tar.gz; else shasum -a 256 ./*.tar.gz; fi |
                sed 's|  \./|  |' >SHA256SUMS
            # A whole wrong hash (64 zeros): changing one character could leave it
            # unchanged, when the real hash already has that character there.
            if [[ -f $case_dir/bad-sums ]]; then
                awk '{ printf "%064d  %s\n", 0, $2 }' SHA256SUMS >SHA256SUMS.bad
                mv SHA256SUMS.bad SHA256SUMS
            fi
        )
    fi
    [[ -d $case_dir/pre ]] && cp -R "$case_dir/pre/." "$work/"
    [[ -f $case_dir/prepare.sh ]] && (cd "$work" && bash "$case_dir/prepare.sh")

    # Stamp a copy of the kit when the case names a tag, as the release job does.
    kit=$DEPLOY_DIR
    if [[ -f $case_dir/kit-tag || -f $case_dir/kit-dir-name ]]; then
        kit=$tmp/kit
        [[ -f $case_dir/kit-dir-name ]] && kit=$work/$(cat "$case_dir/kit-dir-name")
        mkdir -p "$kit"
        cp -R "$DEPLOY_DIR/setup.sh" "$DEPLOY_DIR/update.sh" "$DEPLOY_DIR/lib" "$kit/"
        if [[ -f $case_dir/kit-tag ]]; then
            sed -i.orig "s/__IMAGE_TAG__/$(cat "$case_dir/kit-tag")/" "$kit/setup.sh"
            rm -f "$kit/setup.sh.orig"
        fi
    fi

    local entry=setup.sh
    [[ -f $case_dir/entry ]] && entry=$(cat "$case_dir/entry")

    run_dir=$work
    [[ -f $case_dir/workdir ]] && run_dir=$work/$(cat "$case_dir/workdir")
    [[ -f $case_dir/kit-dir-name ]] && run_dir=$kit
    mkdir -p "$run_dir" "$work/home"

    (
        cd "$run_dir"
        PATH="$tmp/bin:$PATH" WORK="$work" HOME="$work/home" \
            FAKE_SCENARIO="$case_dir/scenario.sh" FAKE_TESTS_DIR="$TESTS_DIR" \
            FAKE_DOCKER_LOG="$run_dir/docker-calls.txt" \
            FAKE_LATEST_TAG="$latest" FAKE_RELEASE_DIR="$tmp/release" FAKE_OFFLINE="$offline" \
            FAKE_GH_MODE="$gh_mode" \
            SETUP_NOW=20261215-120000 SETUP_POLL_SECONDS=0 SETUP_HEALTH_TIMEOUT=1 \
            bash "$kit/$entry" <"$case_dir/answers" >"$tmp/output" 2>&1
    ) || code=$?

    local want_exit=0
    [[ -f $case_dir/expect-exit ]] && want_exit=$(cat "$case_dir/expect-exit")
    [[ $code == "$want_exit" ]] || failures+=("exit status $code, want $want_exit")

    if [[ -d $case_dir/expected ]]; then
        local f rel
        while IFS= read -r f; do
            rel=${f#"$case_dir/expected/"}
            if [[ ! -f $run_dir/$rel ]]; then
                failures+=("missing file $rel")
            elif ! diff -u "$f" "$run_dir/$rel" >"$tmp/diff" 2>&1; then
                failures+=("$rel differs:"$'\n'"$(cat "$tmp/diff")")
            fi
        done < <(find "$case_dir/expected" -type f | sort)
    fi

    local line
    if [[ -f $case_dir/expect-output ]]; then
        while IFS= read -r line; do
            [[ -z $line ]] && continue
            grep -qF -- "$line" "$tmp/output" || failures+=("output lacks: $line")
        done <"$case_dir/expect-output"
    fi
    if [[ -f $case_dir/expect-absent ]]; then
        while IFS= read -r line; do
            [[ -z $line ]] && continue
            grep -qF -- "$line" "$tmp/output" && failures+=("output has: $line")
        done <"$case_dir/expect-absent"
    fi
    if [[ -f $case_dir/check.sh ]]; then
        local check_out
        if ! check_out=$(cd "$run_dir" && OUTPUT="$tmp/output" WORK="$work" KIT="$kit" bash "$case_dir/check.sh" 2>&1); then
            failures+=("check.sh: $check_out")
        fi
    fi

    if ((${#failures[@]} == 0)); then
        echo "PASS $name"
        rm -rf "$tmp"
        return 0
    fi
    echo "FAIL $name"
    printf '  - %s\n' "${failures[@]}"
    echo "  --- output ---"
    sed 's/^/  | /' "$tmp/output"
    rm -rf "$tmp"
    return 1
}

cases=()
if (($# > 0)); then
    for n in "$@"; do cases+=("$TESTS_DIR/cases/$n"); done
else
    for d in "$TESTS_DIR"/cases/*/; do cases+=("${d%/}"); done
fi

failed=0
for c in "${cases[@]}"; do
    run_case "$c" || failed=$((failed + 1))
done
echo "${#cases[@]} cases, $failed failed"
((failed == 0))
