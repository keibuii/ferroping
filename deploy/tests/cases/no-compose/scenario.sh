respond() {
    case "$*" in
        "compose version"*) echo "docker: 'compose' is not a docker command." >&2; return 1 ;;
        *) base_respond "$@" ;;
    esac
}
