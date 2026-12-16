# shellcheck shell=bash
# Messages and prompts for setup.sh.
#
# Prompts read one line from stdin, so the script also works with answers piped in
# (the tests do that). An answer is returned in the global ANSWER rather than printed:
# a prompt run inside $(...) would put its `die` in a subshell.

if [[ -t 1 ]]; then
    BOLD=$'\e[1m' DIM=$'\e[2m' YELLOW=$'\e[33m' RED=$'\e[31m' RESET=$'\e[0m'
else
    BOLD='' DIM='' YELLOW='' RED='' RESET=''
fi
ANSWER=''

say() { printf '%s\n' "$*"; }
heading() { printf '\n%s%s%s\n' "$BOLD" "$*" "$RESET"; }
warn() { printf '%swarning:%s %s\n' "$YELLOW" "$RESET" "$*" >&2; }
die() {
    printf '%serror:%s %s\n' "$RED" "$RESET" "$*" >&2
    exit 1
}

# read_answer: one line of stdin into ANSWER; stops the script when input ends, so a
# prompt never loops forever on a closed stdin.
read_answer() {
    local line
    if ! IFS= read -r line; then
        printf '\n'
        die "input ended before setup was complete"
    fi
    # Piped answers are not echoed by a terminal: echo them, so the output reads well.
    [[ -t 0 ]] || printf '%s\n' "$line"
    # Trim surrounding spaces.
    line=${line#"${line%%[![:space:]]*}"}
    ANSWER=${line%"${line##*[![:space:]]}"}
}

# ask PROMPT [DEFAULT]: free text; an empty line takes DEFAULT.
ask() {
    local prompt=$1 default=${2-}
    if [[ -n $default ]]; then
        printf '%s %s[%s]%s: ' "$prompt" "$DIM" "$default" "$RESET"
    else
        printf '%s: ' "$prompt"
    fi
    read_answer
    [[ -z $ANSWER ]] && ANSWER=$default
    return 0
}

# ask_choice PROMPT DEFAULT_KEY KEY=LABEL...: a numbered menu; ANSWER is the chosen key.
ask_choice() {
    local prompt=$1 default=$2 option key
    shift 2
    while true; do
        say "$prompt"
        for option in "$@"; do
            printf '  %s) %s\n' "${option%%=*}" "${option#*=}"
        done
        ask "Choice" "$default"
        for option in "$@"; do
            key=${option%%=*}
            [[ $ANSWER == "$key" ]] && return 0
        done
        say "Please type one of the choices."
    done
}

# ask_yes_no PROMPT DEFAULT(y|n): exit status 0 for yes.
ask_yes_no() {
    local prompt=$1 default=$2 hint='[y/N]'
    [[ $default == y ]] && hint='[Y/n]'
    while true; do
        printf '%s %s: ' "$prompt" "$hint"
        read_answer
        case ${ANSWER,,} in
            '') [[ $default == y ]]; return ;;
            y | yes) return 0 ;;
            n | no) return 1 ;;
            *) say "Please answer y or n." ;;
        esac
    done
}
